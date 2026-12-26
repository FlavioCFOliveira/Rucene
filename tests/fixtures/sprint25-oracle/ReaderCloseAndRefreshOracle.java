/*
 * Licensed to the Apache Software Foundation (ASF) under one or more
 * contributor license agreements.  See the NOTICE file distributed with
 * this work for additional information regarding copyright ownership.
 * The ASF licenses this file to You under the Apache License, Version 2.0
 * (the "License"); you may not use this file except in compliance with
 * the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

import java.io.IOException;
import java.io.PrintStream;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.NumericDocValuesField;
import org.apache.lucene.document.TextField;
import org.apache.lucene.index.CodecReader;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.FilterCodecReader;
import org.apache.lucene.index.FilterLeafReader;
import org.apache.lucene.index.IndexReader;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.LeafReader;
import org.apache.lucene.index.MultiReader;
import org.apache.lucene.search.ReferenceManager;
import org.apache.lucene.store.AlreadyClosedException;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FilterDirectory;
import org.apache.lucene.store.FilterIndexInput;
import org.apache.lucene.store.IOContext;
import org.apache.lucene.store.IndexInput;
import org.apache.lucene.store.IndexOutput;

/**
 * What {@code IndexReader.decRef()} throws and runs when closing fails (rmp #804), and which failures
 * {@code SegmentReader} reports when several occur (rmp #807, #861); which ones the flush of a segment
 * reports when the postings and the close of the norms fail (rmp #865); what happens when a closed
 * listener adds another one (rmp #808); and what a {@code ReferenceManager} does when a listener refreshes it again
 * (rmp #803). The Rust side is {@code tests/reader_close_and_nested_refresh.rs}, which prints the
 * same lines.
 *
 * <p>Usage: {@code ReaderCloseAndRefreshOracle close | segment-close | norms-close | listeners | refresh}.
 */
public class ReaderCloseAndRefreshOracle {

  private static final PrintStream OUT = new PrintStream(System.out, true, StandardCharsets.UTF_8);

  public static void main(String[] args) throws Exception {
    switch (args[0]) {
      case "close" -> close();
      case "segment-close" -> segmentClose();
      case "norms-close" -> normsClose();
      case "listeners" -> listeners();
      case "refresh" -> refresh();
      default -> throw new IllegalArgumentException(args[0]);
    }
  }

  // -------------------------------------------------------------------------
  // IndexReader.decRef()
  // -------------------------------------------------------------------------

  /** What a step of the close throws. */
  private enum Failure {
    NONE,
    IO,
    RUNTIME;

    void raise(String message) throws IOException {
      switch (this) {
        case NONE -> {}
        case IO -> throw new IOException(message);
        case RUNTIME -> throw new IllegalStateException(message);
      }
    }
  }

  private static void close() throws IOException {
    try (Directory dir = new ByteBuffersDirectory()) {
      try (IndexWriter writer = new IndexWriter(dir, new IndexWriterConfig(null))) {
        writer.addDocument(new Document());
      }
      try (DirectoryReader reader = DirectoryReader.open(dir)) {
        LeafReader leaf = reader.leaves().get(0).reader();
        for (Failure doClose : Failure.values()) {
          for (Failure listeners : Failure.values()) {
            closeOnce(leaf, doClose, listeners);
          }
        }
      }
    }
  }

  private static void closeOnce(LeafReader leaf, Failure doClose, Failure listeners)
      throws IOException {
    OUT.println("case doClose=" + doClose + " listeners=" + listeners);
    HookedReader child = new HookedReader(leaf, doClose, listeners);
    child.parent = new MultiReader(child);
    OUT.println("before: parent " + state(child.parent));
    attempt("decRef", child::decRef);
    OUT.println("after: refCount " + child.getRefCount() + ", parent " + state(child.parent));
    attempt("decRef", child::decRef);
  }

  private interface Action {
    void run() throws Exception;
  }

  private static void attempt(String name, Action action) {
    try {
      action.run();
      OUT.println(name + " completed");
    } catch (Throwable t) {
      OUT.println(name + " threw " + t);
      for (Throwable suppressed : t.getSuppressed()) {
        OUT.println("  suppressed " + suppressed);
      }
    }
  }

  /** Whether {@code ensureOpen()} passes: {@code leaves()} calls it first. */
  private static String state(IndexReader reader) {
    try {
      reader.leaves();
      return "open";
    } catch (AlreadyClosedException e) {
      return e.toString();
    }
  }

  private static final class HookedReader extends FilterLeafReader {
    private final Failure doClose;
    private final Failure listeners;
    private IndexReader parent;

    HookedReader(LeafReader in, Failure doClose, Failure listeners) {
      super(in);
      this.doClose = doClose;
      this.listeners = listeners;
    }

    @Override
    protected void doClose() throws IOException {
      OUT.println("doClose: parent " + state(parent));
      doClose.raise("doClose");
    }

    @Override
    protected void notifyReaderClosedListeners() throws IOException {
      OUT.println("listeners: parent " + state(parent));
      listeners.raise("listeners");
    }

    @Override
    public CacheHelper getCoreCacheHelper() {
      return null;
    }

    @Override
    public CacheHelper getReaderCacheHelper() {
      return null;
    }
  }

  // -------------------------------------------------------------------------
  // SegmentReader.doClose()
  // -------------------------------------------------------------------------

  private static void segmentClose() throws IOException {
    for (Failure producer : Failure.values()) {
      for (Failure listener : Failure.values()) {
        for (Failure docValues : Failure.values()) {
          closeOnce(producer, listener, docValues);
        }
      }
    }
  }

  private static void closeOnce(Failure producer, Failure listener, Failure docValues)
      throws IOException {
    OUT.println(
        "case producer=" + producer + " listener=" + listener + " docValues=" + docValues);
    Directory dir = new CloseFailingDirectory(producer, docValues, Failure.NONE, Failure.NONE);
    index(dir);
    LeafReader leaf = DirectoryReader.open(dir).leaves().get(0).reader();
    leaf.getCoreCacheHelper()
        .addClosedListener(
            key -> {
              OUT.println("listener runs");
              listener.raise("listener");
            });
    attempt("decRef", leaf::decRef);
  }

  /** One segment, not compound, with a numeric doc value. */
  private static void index(Directory dir) throws IOException {
    IndexWriterConfig config = new IndexWriterConfig(null).setUseCompoundFile(false);
    try (IndexWriter writer = new IndexWriter(dir, config)) {
      Document document = new Document();
      document.add(new NumericDocValuesField("price", 1));
      writer.addDocument(document);
    }
  }

  /**
   * Fails the creation of a file of the postings, and the close of the stored fields, a producer of
   * the core, of the doc values and of the norms.
   */
  private static final class CloseFailingDirectory extends FilterDirectory {
    private final Failure producer;
    private final Failure docValues;
    private final Failure postings;
    private final Failure norms;

    CloseFailingDirectory(Failure producer, Failure docValues, Failure postings, Failure norms) {
      super(new ByteBuffersDirectory());
      this.producer = producer;
      this.docValues = docValues;
      this.postings = postings;
      this.norms = norms;
    }

    @Override
    public IndexOutput createOutput(String name, IOContext context) throws IOException {
      if (name.endsWith(".doc")) {
        postings.raise("postings");
      }
      return super.createOutput(name, context);
    }

    @Override
    public IndexInput openInput(String name, IOContext context) throws IOException {
      IndexInput input = super.openInput(name, context);
      String closed;
      Failure failure;
      if (name.endsWith(".fdt")) {
        closed = "producer";
        failure = producer;
      } else if (name.endsWith(".dvd")) {
        closed = "docValues";
        failure = docValues;
      } else if (name.endsWith(".nvd")) {
        closed = "norms";
        failure = norms;
      } else {
        return input;
      }
      return new FilterIndexInput(input.toString(), input) {
        @Override
        public void close() throws IOException {
          super.close();
          OUT.println(closed + " closed");
          failure.raise(closed);
        }
      };
    }
  }

  // -------------------------------------------------------------------------
  // IndexingChain.flush(): the norms producer
  // -------------------------------------------------------------------------

  private static void normsClose() throws IOException {
    for (Failure postings : Failure.values()) {
      for (Failure norms : Failure.values()) {
        flushOnce(postings, norms);
      }
    }
  }

  private static void flushOnce(Failure postings, Failure norms) throws IOException {
    OUT.println("case postings=" + postings + " norms=" + norms);
    Directory dir = new CloseFailingDirectory(Failure.NONE, Failure.NONE, postings, norms);
    IndexWriter writer =
        new IndexWriter(dir, new IndexWriterConfig().setUseCompoundFile(false));
    Document document = new Document();
    document.add(new TextField("text", "a", Field.Store.NO));
    writer.addDocument(document);
    attempt("flush", writer::flush);
    writer.rollback();
  }

  // -------------------------------------------------------------------------
  // CacheHelper.addClosedListener(ClosedListener) from a listener
  // -------------------------------------------------------------------------

  /** Whose listeners are notified. */
  private enum Kind {
    CORE,
    SEGMENT,
    DIRECTORY
  }

  /** What the listeners of a case do. */
  private enum Case {
    LAST_ADDS,
    FIRST_ADDS,
    FIRST_ADDS_AND_FAILS,
    FIRST_ADDS_A_KNOWN_ONE,
    ANOTHER_THREAD_ADDS,
    ADDS_WHILE_THE_READER_CLOSES
  }

  private static void listeners() throws Exception {
    for (Kind kind : Kind.values()) {
      for (Case c : Case.values()) {
        notifyOnce(kind, c);
      }
    }
  }

  private static void notifyOnce(Kind kind, Case c) throws Exception {
    OUT.println("case " + kind + " " + c);
    Directory dir = new ByteBuffersDirectory();
    index(dir);
    DirectoryReader reader = DirectoryReader.open(dir);
    LeafReader leaf = reader.leaves().get(0).reader();
    IndexReader.CacheHelper helper =
        switch (kind) {
          case CORE -> leaf.getCoreCacheHelper();
          case SEGMENT -> leaf.getReaderCacheHelper();
          case DIRECTORY -> reader.getReaderCacheHelper();
        };
    List<Thread> threads = new ArrayList<>();
    Listener plain = new Listener("plain", () -> {});
    Listener added = new Listener("added", () -> {});
    Listener adding =
        new Listener(
            "adding",
            () -> {
              switch (c) {
                case ANOTHER_THREAD_ADDS -> {
                  Thread thread = new Thread(() -> helper.addClosedListener(added));
                  thread.start();
                  thread.join(1000);
                  OUT.println("another thread " + (thread.isAlive() ? "waits" : "returned"));
                  threads.add(thread);
                }
                case FIRST_ADDS_A_KNOWN_ONE -> helper.addClosedListener(plain);
                default -> helper.addClosedListener(added);
              }
              OUT.println("adding returned");
              if (c == Case.FIRST_ADDS_AND_FAILS) {
                throw new IOException("adding");
              }
            });
    if (c == Case.LAST_ADDS) {
      helper.addClosedListener(plain);
      helper.addClosedListener(adding);
    } else {
      helper.addClosedListener(adding);
      helper.addClosedListener(plain);
    }

    if (c == Case.ADDS_WHILE_THE_READER_CLOSES) {
      attempt("close", kind == Kind.DIRECTORY ? reader::decRef : leaf::decRef);
      return;
    }
    if (kind == Kind.CORE) {
      // Closes the core of a reader that stays open.
      attempt("notify", new ClosingFilter((CodecReader) leaf)::decRef);
    } else {
      IndexReader notified = kind == Kind.SEGMENT ? leaf : reader;
      attempt("notify", () -> notifyReaderClosedListeners(notified));
      attempt("notify again", () -> notifyReaderClosedListeners(notified));
    }
    for (Thread thread : threads) {
      thread.join();
      OUT.println("another thread ended");
    }
  }

  private static void notifyReaderClosedListeners(IndexReader reader) throws Exception {
    Method method = IndexReader.class.getDeclaredMethod("notifyReaderClosedListeners");
    method.setAccessible(true);
    try {
      method.invoke(reader);
    } catch (InvocationTargetException e) {
      if (e.getCause() instanceof Exception cause) {
        throw cause;
      }
      throw e;
    }
  }

  private static final class Listener implements IndexReader.ClosedListener {
    private final String name;
    private final Action action;

    Listener(String name, Action action) {
      this.name = name;
      this.action = action;
    }

    @Override
    public void onClose(IndexReader.CacheKey key) throws IOException {
      OUT.println(name + " runs");
      try {
        action.run();
      } catch (IOException | RuntimeException e) {
        throw e;
      } catch (Exception e) {
        throw new AssertionError(e);
      }
    }
  }

  private static final class ClosingFilter extends FilterCodecReader {
    ClosingFilter(CodecReader in) {
      super(in);
    }

    @Override
    public CacheHelper getCoreCacheHelper() {
      return null;
    }

    @Override
    public CacheHelper getReaderCacheHelper() {
      return null;
    }
  }

  // -------------------------------------------------------------------------
  // ReferenceManager
  // -------------------------------------------------------------------------

  private static void refresh() throws Exception {
    for (boolean outerBlocking : new boolean[] {false, true}) {
      for (boolean innerBlocking : new boolean[] {false, true}) {
        refreshOnce(outerBlocking, innerBlocking);
      }
    }
  }

  private static void refreshOnce(boolean outerBlocking, boolean innerBlocking) throws Exception {
    OUT.println("case outer=" + method(outerBlocking) + " inner=" + method(innerBlocking));
    Manager manager = new Manager();
    manager.addListener(new NestedRefresh(manager, innerBlocking));
    OUT.println("outer " + call(manager, outerBlocking));
    OUT.println(onAnotherThread(manager));
    manager.printCounts();
    manager.close();
    manager.printCounts();
  }

  private static String method(boolean blocking) {
    return blocking ? "maybeRefreshBlocking" : "maybeRefresh";
  }

  private static String call(Manager manager, boolean blocking) throws IOException {
    if (blocking) {
      manager.maybeRefreshBlocking();
      return "returned";
    }
    return "returned " + manager.maybeRefresh();
  }

  private static String onAnotherThread(Manager manager) {
    String[] result = new String[1];
    Thread thread =
        new Thread(
            () -> {
              try {
                result[0] = "another thread " + call(manager, false);
              } catch (IOException e) {
                result[0] = e.toString();
              }
            });
    thread.start();
    try {
      thread.join();
    } catch (InterruptedException e) {
      throw new AssertionError(e);
    }
    return result[0];
  }

  /** A counted reference. */
  private static final class Reference {
    final int id;
    final AtomicInteger count = new AtomicInteger(1);

    Reference(int id) {
      this.id = id;
    }
  }

  /** Gives a new reference at every refresh. */
  private static final class Manager extends ReferenceManager<Reference> {
    private final List<Reference> all = new ArrayList<>();

    Manager() {
      current = next();
    }

    private Reference next() {
      Reference reference = new Reference(all.size());
      all.add(reference);
      return reference;
    }

    void printCounts() {
      StringBuilder counts = new StringBuilder("counts");
      for (Reference reference : all) {
        counts.append(' ').append(reference.count.get());
      }
      OUT.println(counts);
    }

    @Override
    protected void decRef(Reference reference) {
      reference.count.decrementAndGet();
    }

    @Override
    protected Reference refreshIfNeeded(Reference reference) {
      Reference fresh = next();
      OUT.println("refreshIfNeeded " + reference.id + " -> " + fresh.id);
      return fresh;
    }

    @Override
    protected boolean tryIncRef(Reference reference) {
      int count;
      while ((count = reference.count.get()) > 0) {
        if (reference.count.compareAndSet(count, count + 1)) {
          return true;
        }
      }
      return false;
    }

    @Override
    protected int getRefCount(Reference reference) {
      return reference.count.get();
    }

    @Override
    protected void afterMaybeRefresh() {
      OUT.println("afterMaybeRefresh");
    }
  }

  /** Refreshes the manager again from its first {@code beforeRefresh()}. */
  private static final class NestedRefresh implements ReferenceManager.RefreshListener {
    private final Manager manager;
    private final boolean blocking;
    private boolean entered;

    NestedRefresh(Manager manager, boolean blocking) {
      this.manager = manager;
      this.blocking = blocking;
    }

    @Override
    public void beforeRefresh() throws IOException {
      OUT.println("beforeRefresh");
      if (entered == false) {
        entered = true;
        OUT.println(onAnotherThread(manager));
        OUT.println("inner " + call(manager, blocking));
        // The outer refresh still holds the lock.
        OUT.println(onAnotherThread(manager));
      }
    }

    @Override
    public void afterRefresh(boolean didRefresh) throws IOException {
      Reference current = manager.acquire();
      OUT.println("afterRefresh " + didRefresh + ", current " + current.id);
      manager.release(current);
    }
  }
}
