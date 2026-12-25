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
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;
import org.apache.lucene.document.Document;
import org.apache.lucene.index.DirectoryReader;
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

/**
 * What {@code IndexReader.decRef()} throws and runs when closing fails (rmp #804), and what a {@code
 * ReferenceManager} does when a listener refreshes it again (rmp #803). The Rust side is {@code
 * tests/reader_close_and_nested_refresh.rs}, which prints the same lines.
 *
 * <p>Usage: {@code ReaderCloseAndRefreshOracle close | refresh}.
 */
public class ReaderCloseAndRefreshOracle {

  private static final PrintStream OUT = new PrintStream(System.out, true, StandardCharsets.UTF_8);

  public static void main(String[] args) throws Exception {
    switch (args[0]) {
      case "close" -> close();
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
    decRef(child);
    OUT.println("after: refCount " + child.getRefCount() + ", parent " + state(child.parent));
    decRef(child);
  }

  private static void decRef(IndexReader reader) {
    try {
      reader.decRef();
      OUT.println("decRef completed");
    } catch (Throwable t) {
      OUT.println("decRef threw " + t);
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
