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
import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.PrintStream;
import java.util.List;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.NumericDocValuesField;
import org.apache.lucene.document.StringField;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.NoMergePolicy;
import org.apache.lucene.index.SerialMergeScheduler;
import org.apache.lucene.index.Term;
import org.apache.lucene.search.TermQuery;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FilterDirectory;
import org.apache.lucene.store.IOContext;
import org.apache.lucene.store.IndexOutput;
import org.apache.lucene.util.InfoStream;

/**
 * What {@code IndexWriter} reports on its {@link InfoStream} while it flushes segments, freezes and
 * applies deletes and updates, stalls, and aborts (rmp #809, #823, #862). The Rust side is {@code
 * tests/flush_info_stream.rs}, which prints the same lines.
 *
 * <p>Only durations and segment ids are masked: the RAM and the sizes are those of the writer.
 */
public class FlushInfoStreamOracle {
  private static final PrintStream OUT =
      new PrintStream(new FileOutputStream(FileDescriptor.out), true);

  /** The components the writer may report on; {@code DWFC} enables the stall messages. */
  private static final List<String> COMPONENTS = List.of("BD", "DW", "DWPT", "FP", "IW", "DWFC");

  /**
   * The messages the scenarios reach: {@code component: text it contains}. They are compared, and so
   * is any other one of {@code DWPT} but those of {@link #UNSTABLE}.
   */
  private static final List<String> MESSAGES =
      List.of(
          "BD: compressed ",
          "BD: applyTermDeletes ",
          "BD: applyQueryDeletes ",
          "BD: applyDocValuesUpdates ",
          "DW: startFlushOneDWPT",
          "DW: startFullFlush",
          "DW: flush naked frozen global deletes",
          "DW: finishFullFlush ",
          "DW: lockAndAbortAll",
          "DW: unlockAllAbortedThread",
          "DW: stalling flushes",
          "DWPT: flush postings as segment ",
          "DWPT: flushed codec=",
          "DWPT: flushed: segment=",
          "DWPT: flush time ",
          "DWPT: hit exception creating compound file ",
          "DWPT: now abort",
          "DWPT: done abort",
          "FP: thread state has ",
          "FP: in-use non-flushing threads states",
          "IW: ms to write norms",
          "IW: ms to write docValues",
          "IW: ms to write points",
          "IW: ms to write vectors",
          "IW: ms to finish stored fields",
          "IW: ms to write postings and finish vectors",
          "IW: ms to write fieldInfos");

  /** The messages of {@code DWPT} that print an identity hash or the order of a hash set. */
  private static final List<String> UNSTABLE = List.of("init seg=", "flushedFiles=");

  public static void main(String[] args) throws Exception {
    for (String name : List.of("main", "flusher")) {
      Thread thread = new Thread(FlushInfoStreamOracle::scenarios, name);
      thread.start();
      thread.join();
    }
  }

  private static void scenarios() {
    try {
      deletesAndUpdates();
      deleteAll();
      failingDeleteAll();
      stall();
      flushNextBuffer();
      failingCompoundFile();
    } catch (Exception e) {
      throw new AssertionError(e);
    }
  }

  // -------------------------------------------------------------------------
  // Scenarios
  // -------------------------------------------------------------------------

  private static void deletesAndUpdates() throws Exception {
    begin("deletes and updates");
    IndexWriter writer = new IndexWriter(new ByteBuffersDirectory(), config(new Messages()));
    add(writer, 0, 10);
    attempt("flush", writer::flush);
    add(writer, 10, 15);
    writer.deleteDocuments(id(3));
    writer.deleteDocuments(id(12));
    writer.deleteDocuments(new TermQuery(id(5)));
    writer.updateNumericDocValue(id(7), "price", 70);
    writer.updateNumericDocValue(id(13), "price", 130);
    attempt("flush", writer::flush);
    writer.deleteDocuments(id(1), id(14));
    attempt("commit", writer::commit);
    writer.rollback();
  }

  private static void deleteAll() throws Exception {
    begin("delete all");
    IndexWriter writer = new IndexWriter(new ByteBuffersDirectory(), config(new Messages()));
    add(writer, 0, 3);
    attempt("flush", writer::flush);
    add(writer, 3, 5);
    attempt("deleteAll", writer::deleteAll);
    writer.rollback();
  }

  private static void failingDeleteAll() throws Exception {
    begin("failing delete all");
    Messages messages = new Messages();
    IndexWriter writer = new IndexWriter(new ByteBuffersDirectory(), config(messages));
    add(writer, 0, 3);
    messages.failOnAbort = true;
    attempt("deleteAll", writer::deleteAll);
    messages.failOnAbort = false;
    writer.rollback();
  }

  /** One document that needs more than twice the RAM buffer. */
  private static void stall() throws Exception {
    begin("stall");
    IndexWriter writer =
        new IndexWriter(
            new ByteBuffersDirectory(), config(new Messages()).setRAMBufferSizeMB(0.125));
    Document document = new Document();
    for (int i = 0; i < 20; i++) {
      document.add(new StringField("text", "x".repeat(30000) + i, Field.Store.NO));
    }
    attempt("addDocument", () -> writer.addDocument(document));
    writer.rollback();
  }

  private static void flushNextBuffer() throws Exception {
    begin("flush next buffer");
    IndexWriter writer = new IndexWriter(new ByteBuffersDirectory(), config(new Messages()));
    attempt("flushNextBuffer", writer::flushNextBuffer);
    add(writer, 0, 3);
    attempt("flushNextBuffer", writer::flushNextBuffer);
    writer.rollback();
  }

  private static void failingCompoundFile() throws Exception {
    begin("failing compound file");
    Directory dir =
        new FilterDirectory(new ByteBuffersDirectory()) {
          @Override
          public IndexOutput createOutput(String name, IOContext context) throws IOException {
            if (name.endsWith(".cfs")) {
              throw new IOException("create " + name);
            }
            return super.createOutput(name, context);
          }
        };
    IndexWriter writer = new IndexWriter(dir, config(new Messages()));
    add(writer, 0, 3);
    attempt("flush", writer::flush);
    writer.rollback();
  }

  // -------------------------------------------------------------------------
  // Helpers
  // -------------------------------------------------------------------------

  private interface Action {
    void run() throws Exception;
  }

  private static void attempt(String name, Action action) {
    try {
      action.run();
      OUT.println(name + " completed");
    } catch (Throwable t) {
      OUT.println(name + " threw " + t);
    }
  }

  private static void begin(String scenario) {
    OUT.println("scenario " + scenario + " on " + Thread.currentThread().getName());
  }

  private static IndexWriterConfig config(InfoStream infoStream) {
    return new IndexWriterConfig(null)
        .setInfoStream(infoStream)
        .setMergePolicy(NoMergePolicy.INSTANCE)
        .setMergeScheduler(new SerialMergeScheduler());
  }

  private static Term id(int id) {
    return new Term("id", Integer.toString(id));
  }

  private static void add(IndexWriter writer, int from, int to) throws IOException {
    for (int i = from; i < to; i++) {
      Document document = new Document();
      document.add(new StringField("id", Integer.toString(i), Field.Store.NO));
      document.add(new NumericDocValuesField("price", i));
      writer.addDocument(document);
    }
  }

  /** Prints the messages to compare. */
  private static final class Messages extends InfoStream {
    private volatile boolean failOnAbort;

    @Override
    public void message(String component, String message) {
      boolean compared =
          component.equals("DWPT")
              ? UNSTABLE.stream().noneMatch(message::contains)
              : MESSAGES.stream()
                  .map(entry -> entry.split(": ", 2))
                  .anyMatch(entry -> entry[0].equals(component) && message.contains(entry[1]));
      if (compared) {
        OUT.println(component + ": " + mask(message));
      }
      if (failOnAbort && component.equals("DWPT") && message.equals("now abort")) {
        throw new IllegalStateException("now abort");
      }
    }

    private static String mask(String message) {
      return message
          .replaceAll("[0-9][0-9.E-]* msec", "TIME msec")
          .replaceAll("flush time [0-9][0-9.E-]* ms", "flush time TIME ms")
          .replaceAll("^[0-9]+ ms to ", "TIME ms to ")
          .replaceAll("\\bid=[0-9a-z]+", "id=ID");
    }

    @Override
    public boolean isEnabled(String component) {
      return COMPONENTS.contains(component);
    }

    @Override
    public void close() {}
  }
}
