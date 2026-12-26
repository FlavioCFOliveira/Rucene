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

import java.util.Random;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.StringField;
import org.apache.lucene.index.ConcurrentMergeScheduler;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.Term;
import org.apache.lucene.index.TieredMergePolicy;
import org.apache.lucene.search.IndexSearcher;
import org.apache.lucene.search.TermQuery;
import org.apache.lucene.store.AlreadyClosedException;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.Directory;
import org.apache.lucene.util.InfoStream;

/**
 * What Lucene 10.6.1 leaves when a writer closes while {@code deleteAll} runs: the workload of
 * {@code tests/merge_abort_stress.rs}. {@code deleteAll} discards the buffered deletes first, and
 * {@code merges.enable()} then throws {@code AlreadyClosedException} over a closing writer, so the
 * segments stay without their deletes, and the next commit writes two live documents with one id.
 *
 * <p>Run: {@code java -ea:org.apache.lucene... -cp lucene-core-10.6.1.jar
 * DeleteAllWhileClosingOracle.java <seconds> <seed>}. Prints the rounds, how many of them cut
 * {@code deleteAll} off, and how many of each kind left a duplicate.
 */
public class DeleteAllWhileClosingOracle {
  static final int INDEXERS = 4;
  static final int IDS = 40;

  interface Op {
    void run(IndexWriter writer) throws Exception;
  }

  static final AtomicBoolean cutOff = new AtomicBoolean();
  static final AtomicReference<Throwable> failure = new AtomicReference<>();

  static final InfoStream PROBE =
      new InfoStream() {
        @Override
        public void message(String component, String message) {
          if (message.equals("hit exception during deleteAll")) {
            cutOff.set(true);
          }
        }

        @Override
        public boolean isEnabled(String component) {
          return component.equals("IW");
        }

        @Override
        public void close() {}
      };

  static boolean isAbort(Throwable t) {
    for (; t != null; t = t.getCause()) {
      if (t.toString().contains("merge is aborted")) {
        return true;
      }
    }
    return false;
  }

  static Thread loop(IndexWriter writer, AtomicBoolean closing, int pause, long seed, Op op) {
    Thread thread =
        new Thread(
            () -> {
              Random random = new Random(seed);
              while (true) {
                try {
                  op.run(writer);
                  if (pause > 0) {
                    Thread.sleep(random.nextInt(pause));
                  }
                } catch (AlreadyClosedException e) {
                  if (closing.get() == false) {
                    failure.compareAndSet(null, e);
                  }
                  return;
                } catch (Throwable e) {
                  if (isAbort(e) == false) {
                    failure.compareAndSet(null, e);
                    return;
                  }
                }
              }
            });
    thread.start();
    return thread;
  }

  static void index(IndexWriter writer, int thread, Random random) throws Exception {
    String id = thread + "-" + random.nextInt(IDS);
    Term term = new Term("id", id);
    int kind = random.nextInt(20);
    if (kind < 16) {
      Document doc = new Document();
      doc.add(new StringField("id", id, Field.Store.YES));
      writer.updateDocument(term, doc);
    } else if (kind < 18) {
      writer.deleteDocuments(term);
    } else if (kind == 18) {
      writer.deleteDocuments(new TermQuery(term));
    } else {
      writer.flush();
    }
  }

  static int duplicates(Directory dir) throws Exception {
    if (DirectoryReader.indexExists(dir) == false) {
      return 0;
    }
    int duplicates = 0;
    try (DirectoryReader reader = DirectoryReader.open(dir)) {
      IndexSearcher searcher = new IndexSearcher(reader);
      for (int thread = 0; thread < INDEXERS; thread++) {
        for (int n = 0; n < IDS; n++) {
          if (searcher.count(new TermQuery(new Term("id", thread + "-" + n))) > 1) {
            duplicates++;
          }
        }
      }
    }
    return duplicates;
  }

  public static void main(String[] args) throws Exception {
    long deadline = System.nanoTime() + Long.parseLong(args[0]) * 1_000_000_000L;
    long seed = Long.parseLong(args[1]);
    int rounds = 0, cut = 0, cutWithDuplicates = 0, otherWithDuplicates = 0;
    Directory dir = new ByteBuffersDirectory();
    while (System.nanoTime() < deadline && failure.get() == null) {
      Random random = new Random(seed ^ ((long) rounds << 8));
      cutOff.set(false);
      TieredMergePolicy policy = new TieredMergePolicy();
      policy.setSegmentsPerTier(2);
      IndexWriterConfig config =
          new IndexWriterConfig()
              .setMaxBufferedDocs(10)
              .setMergeScheduler(new ConcurrentMergeScheduler())
              .setMergePolicy(policy)
              .setInfoStream(PROBE);
      config.setMaxFullFlushMergeWaitMillis(rounds % 2 == 1 ? 20 : 0);
      IndexWriter writer = new IndexWriter(dir, config);
      AtomicBoolean closing = new AtomicBoolean();
      Thread[] threads = new Thread[INDEXERS + 4];
      for (int t = 0; t < INDEXERS; t++) {
        int thread = t;
        Random own = new Random(random.nextLong());
        threads[t] = loop(writer, closing, 0, 0, w -> index(w, thread, own));
      }
      threads[INDEXERS] = loop(writer, closing, 10, random.nextLong(), IndexWriter::commit);
      threads[INDEXERS + 1] =
          loop(writer, closing, 5, random.nextLong(), w -> DirectoryReader.open(w).close());
      threads[INDEXERS + 2] =
          loop(writer, closing, 20, random.nextLong(), w -> w.forceMerge(1));
      threads[INDEXERS + 3] =
          loop(writer, closing, 60, random.nextLong(), IndexWriter::deleteAll);
      Thread.sleep(50 + random.nextInt(400));
      boolean rollBack = random.nextInt(3) > 0;
      closing.set(true);
      while (true) {
        try {
          if (rollBack) {
            writer.rollback();
          } else {
            writer.close();
          }
          break;
        } catch (IllegalStateException e) {
          if (String.valueOf(e.getMessage()).startsWith("cannot close: prepareCommit") == false) {
            throw e;
          }
        }
      }
      for (Thread thread : threads) {
        thread.join();
      }
      boolean duplicate = duplicates(dir) > 0;
      if (cutOff.get()) {
        cut++;
        cutWithDuplicates += duplicate ? 1 : 0;
      } else {
        otherWithDuplicates += duplicate ? 1 : 0;
      }
      if (cutOff.get() || duplicate) {
        dir = new ByteBuffersDirectory();
      }
      rounds++;
    }
    System.out.println(
        "rounds=" + rounds + " deleteAllCutOff=" + cut + " ofThemWithDuplicates="
            + cutWithDuplicates + " othersWithDuplicates=" + otherWithDuplicates);
    if (failure.get() != null) {
      failure.get().printStackTrace(System.out);
      System.exit(1);
    }
  }
}
