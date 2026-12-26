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
package org.apache.lucene.index;

import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.Executor;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.SynchronousQueue;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.StringField;
import org.apache.lucene.search.TermQuery;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FilterDirectory;
import org.apache.lucene.store.IOContext;
import org.apache.lucene.store.IndexOutput;
import org.apache.lucene.util.InfoStream;
import org.apache.lucene.util.Version;

/**
 * Oracle of the unit tests of Rucene's {@code index} module that compare a text or an order with
 * Lucene's (rmp #699-#707): {@code java -cp lucene-core.jar RuceneFixIndexOracle.java <case> ...}.
 *
 * <ul>
 *   <li>{@code sort <file>}: every line {@code mode v0,v1,...} sorts the positions with {@code
 *       java.util.List.sort} and prints the order, or the exception, with the number of comparisons
 *       and a digest of their sequence;
 *   <li>{@code dwpt}: {@code DocumentsWriterPerThread.toString()} through a flush and an abort;
 *   <li>{@code packet}: the delete packets a flush pushes, with and without compound files;
 *   <li>{@code pool}: the rejections of a {@code ThreadPoolExecutor} and of the merge scheduler's
 *       executor;
 *   <li>{@code wrap}: {@code wrapForMerge} off a merge thread;
 *   <li>{@code sizes}: {@code CheckIndex} with three threads over six segments, one of them with
 *       unreadable file sizes;
 *   <li>{@code config}: {@code IndexWriterConfig.toString()} with doc-values overlays;
 *   <li>{@code sis}: the {@code SegmentInfos} info stream while a commit is read.
 * </ul>
 */
public final class RuceneFixIndexOracle {

  private static long digest;
  private static int comparisons;

  /** The comparator of {@code mode}; the Rust twin computes the same answers. */
  private static int compare(int mode, long[] values, int a, int b) {
    comparisons++;
    digest = (digest * 1000003 + a) * 1000003 + b;
    if (mode < 0) {
      // Not an order at all: a merge can find it out.
      return ((a * 7 + b * 13) % 5) - 2;
    }
    if (mode > 0 && (a * 31 + b * 17) % mode == 0) {
      return 0;
    }
    return Long.compare(values[a], values[b]);
  }

  private static void sort(Path file) throws Exception {
    for (String line : Files.readAllLines(file, StandardCharsets.UTF_8)) {
      String[] parts = line.split(" ", -1);
      int mode = Integer.parseInt(parts[0]);
      String[] texts = parts[1].isEmpty() ? new String[0] : parts[1].split(",");
      long[] values = new long[texts.length];
      List<Integer> list = new ArrayList<>();
      for (int i = 0; i < texts.length; i++) {
        values[i] = Long.parseLong(texts[i]);
        list.add(i);
      }
      digest = 0;
      comparisons = 0;
      String outcome;
      try {
        list.sort((a, b) -> compare(mode, values, a, b));
        outcome = list.toString().replace(" ", "");
      } catch (IllegalArgumentException e) {
        outcome = e.getMessage();
      }
      System.out.println(comparisons + " " + digest + " " + outcome);
    }
  }

  private static Document doc(String id) {
    Document d = new Document();
    d.add(new StringField("id", id, Field.Store.NO));
    return d;
  }

  private static IndexWriterConfig config(boolean compound) {
    IndexWriterConfig c = new IndexWriterConfig();
    c.setMergePolicy(NoMergePolicy.INSTANCE);
    c.setMergeScheduler(new SerialMergeScheduler());
    c.setUseCompoundFile(compound);
    return c;
  }

  private static DocumentsWriterPerThread writer(IndexWriter w) throws Exception {
    java.lang.reflect.Field field = IndexWriter.class.getDeclaredField("docWriter");
    field.setAccessible(true);
    return ((DocumentsWriter) field.get(w)).perThreadPool.iterator().next();
  }

  private static void fail(IndexWriter w) throws Exception {
    try {
      w.addDocument(doc("x".repeat(40_000)));
      throw new AssertionError("an immense term was accepted");
    } catch (IllegalArgumentException expected) {
      // The document stays reserved and is deleted.
    }
  }

  private static void dwpt() throws Exception {
    try (Directory dir = new ByteBuffersDirectory();
        IndexWriter w = new IndexWriter(dir, config(false))) {
      w.addDocument(doc("0"));
      w.addDocument(doc("1"));
      DocumentsWriterPerThread first = writer(w);
      System.out.println(first);
      fail(w);
      System.out.println(first);
      w.updateDocument(new Term("id", "0"), doc("2"));
      System.out.println(first);
      w.deleteDocuments(new TermQuery(new Term("id", "1")));
      w.addDocument(doc("3"));
      System.out.println(first);
      w.flush();
      System.out.println(first);
      w.addDocument(doc("4"));
      fail(w);
      w.updateDocument(new Term("id", "4"), doc("5"));
      DocumentsWriterPerThread second = writer(w);
      System.out.println(second);
      java.lang.reflect.Field field = IndexWriter.class.getDeclaredField("docWriter");
      field.setAccessible(true);
      ((DocumentsWriter) field.get(w)).abort();
      System.out.println(second);
      w.rollback();
    }
  }

  private static void packet() throws Exception {
    for (boolean compound : new boolean[] {false, true}) {
      try (Directory dir = new ByteBuffersDirectory()) {
        IndexWriterConfig c = config(compound);
        c.setInfoStream(
            new InfoStream() {
              @Override
              public void message(String component, String message) {
                if (component.equals("BD") && message.startsWith("push new packet")) {
                  System.out.println(message);
                }
              }

              @Override
              public boolean isEnabled(String component) {
                return component.equals("BD");
              }

              @Override
              public void close() {}
            });
        try (IndexWriter w = new IndexWriter(dir, c)) {
          w.addDocument(doc("0"));
          w.addDocument(doc("1"));
          w.updateDocument(new Term("id", "0"), doc("2"));
          w.deleteDocuments(new TermQuery(new Term("id", "1")));
          w.addDocument(doc("3"));
          w.commit();
        }
      }
    }
  }

  private static void rejected(Executor executor, Runnable task) {
    try {
      executor.execute(task);
      throw new AssertionError("the task was accepted");
    } catch (RejectedExecutionException e) {
      System.out.println(e.getMessage());
    }
  }

  private static MergePolicy.OneMerge bigMerge(Directory dir) throws Exception {
    try (IndexWriter w = new IndexWriter(dir, config(false))) {
      w.addDocument(doc("0"));
    }
    MergePolicy.OneMerge merge =
        new MergePolicy.OneMerge(new ArrayList<>(SegmentInfos.readLatestCommit(dir).asList()));
    merge.estimatedMergeBytes = 1L << 30;
    return merge;
  }

  private static void pool() throws Exception {
    ThreadPoolExecutor pool =
        new ThreadPoolExecutor(0, 1, 1L, TimeUnit.MINUTES, new SynchronousQueue<>());
    CountDownLatch started = new CountDownLatch(1);
    CountDownLatch release = new CountDownLatch(1);
    pool.execute(
        () -> {
          started.countDown();
          try {
            release.await();
          } catch (InterruptedException e) {
            throw new RuntimeException(e);
          }
        });
    started.await();
    rejected(pool, () -> {});
    pool.shutdown();
    rejected(pool, () -> {});
    release.countDown();
    pool.awaitTermination(1, TimeUnit.MINUTES);
    rejected(pool, () -> {});

    try (Directory dir = new ByteBuffersDirectory()) {
      ConcurrentMergeScheduler cms = new ConcurrentMergeScheduler();
      cms.setMaxMergesAndThreads(8, 4);
      cms.initialize(InfoStream.NO_OUTPUT, dir);
      Executor executor = cms.getIntraMergeExecutor(bigMerge(dir));
      cms.close();
      rejected(executor, () -> {});
    }
  }

  private static void onThread(String name, java.util.concurrent.Callable<Void> body)
      throws Exception {
    Throwable[] failure = new Throwable[1];
    Thread thread =
        new Thread(
            () -> {
              try {
                body.call();
              } catch (Throwable t) {
                failure[0] = t;
              }
            },
            name);
    thread.start();
    thread.join();
    if (failure[0] != null) {
      throw new AssertionError(failure[0]);
    }
  }

  private static void wrap() throws Exception {
    onThread(
        "not-a-merge",
        () -> {
          try (Directory dir = new ByteBuffersDirectory()) {
            ConcurrentMergeScheduler cms = new ConcurrentMergeScheduler();
            cms.initialize(InfoStream.NO_OUTPUT, dir);
            try {
              cms.wrapForMerge(bigMerge(dir), dir);
              System.out.println("no error");
            } catch (AssertionError e) {
              System.out.println(e.getMessage());
            }
          }
          return null;
        });
  }

  /**
   * Six segments of 1, 200, 400, ... documents; {@code fileLength} fails for the files of {@code
   * unreadable}.
   */
  private static void sizes(String unreadable) throws Exception {
    try (Directory inner = new ByteBuffersDirectory()) {
      try (IndexWriter w = new IndexWriter(inner, config(false))) {
        int id = 0;
        for (int segment : new int[] {3, 0, 5, 1, 4, 2}) {
          for (int i = 0; i < 1 + segment * 200; i++) {
            w.addDocument(doc("document-" + id++));
          }
          w.commit();
        }
      }
      Directory dir =
          new FilterDirectory(inner) {
            @Override
            public long fileLength(String name) throws java.io.IOException {
              if (name.startsWith(unreadable)) {
                throw new java.io.IOException("unreadable " + name);
              }
              return super.fileLength(name);
            }
          };
      java.io.ByteArrayOutputStream bytes = new java.io.ByteArrayOutputStream();
      try (CheckIndex check = new CheckIndex(dir)) {
        check.setInfoStream(new PrintStream(bytes, true, StandardCharsets.UTF_8));
        check.setThreadCount(3);
        CheckIndex.Status status = check.checkIndex();
        System.out.println("clean=" + status.clean + " bad=" + status.numBadSegments);
      }
      for (String line : bytes.toString(StandardCharsets.UTF_8).split("\n")) {
        if (line.contains(" of 6: name=")
            || line.startsWith("ERROR")
            || line.startsWith("java.io.IOException")) {
          System.out.println(line);
        }
      }
    }
  }

  private static void sis() throws Exception {
    onThread(
        "reader",
        () -> {
          SegmentInfos.setInfoStream(new PrintStream(System.out, true, StandardCharsets.UTF_8));
          try (Directory dir = new ByteBuffersDirectory()) {
            read(dir);
            new SegmentInfos(Version.LATEST.major).commit(dir);
            read(dir);
            try (IndexOutput out = dir.createOutput("segments_2", IOContext.DEFAULT)) {
              out.writeBytes(new byte[20], 20);
            }
            read(dir);
            // Read as generation 10 in base 36.
            dir.createOutput("segments_a", IOContext.DEFAULT).close();
            read(dir);
          }
          return null;
        });
  }

  private static void read(Directory dir) throws Exception {
    try {
      SegmentInfos.readLatestCommit(dir);
    } catch (java.io.IOException e) {
      // The info stream has told what happened.
    }
  }

  public static void main(String[] args) throws Exception {
    switch (args[0]) {
      case "sort" -> sort(Path.of(args[1]));
      case "dwpt" -> dwpt();
      case "packet" -> packet();
      case "pool" -> pool();
      case "wrap" -> wrap();
      case "sizes" -> sizes(args[1]);
      case "sis" -> sis();
      case "config" -> {
        IndexWriterConfig c = new IndexWriterConfig();
        // Absent from Lucene 10.5.0, which also compiles this file.
        IndexWriterConfig.class.getMethod("setMaxDocValuesOverlays", int.class).invoke(c, 3);
        System.out.print(c);
      }
      default -> throw new IllegalArgumentException(args[0]);
    }
  }
}
