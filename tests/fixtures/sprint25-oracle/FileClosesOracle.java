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
import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.List;
import java.util.TreeSet;
import org.apache.lucene.codecs.Codec;
import org.apache.lucene.codecs.KnnVectorsFormat;
import org.apache.lucene.codecs.PostingsFormat;
import org.apache.lucene.codecs.lucene104.Lucene104Codec;
import org.apache.lucene.codecs.lucene104.Lucene104HnswScalarQuantizedVectorsFormat;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.FieldType;
import org.apache.lucene.document.KnnByteVectorField;
import org.apache.lucene.document.KnnFloatVectorField;
import org.apache.lucene.document.LongPoint;
import org.apache.lucene.document.NumericDocValuesField;
import org.apache.lucene.document.SortedDocValuesField;
import org.apache.lucene.document.SortedSetDocValuesField;
import org.apache.lucene.document.StoredField;
import org.apache.lucene.document.StringField;
import org.apache.lucene.document.TextField;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.LeafReaderContext;
import org.apache.lucene.index.LogDocMergePolicy;
import org.apache.lucene.index.SerialMergeScheduler;
import org.apache.lucene.index.Term;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FilterDirectory;
import org.apache.lucene.store.IOContext;
import org.apache.lucene.store.IndexInput;
import org.apache.lucene.store.IndexOutput;
import org.apache.lucene.util.BytesRef;
import org.apache.lucene.util.bkd.BKDConfig;
import org.apache.lucene.util.bkd.BKDWriter;

/**
 * How often Lucene closes every file it opens, when nothing fails and when one operation on one file
 * throws. The Rust side is {@code crates/rucene-codecs/tests/close_after_failure.rs}, which runs the
 * same operations and prints the same lines.
 *
 * <p>The argument names what is run. Every file is failed when its first, its middle and its last
 * byte (a {@code .si}: the first two) are read or written, with an {@code IOException} and with a {@code RuntimeException}. A line
 * gives the fault, whether it was raised, the number of files opened, and the closes of every file
 * that was not closed exactly once.
 */
public class FileClosesOracle {
  private interface Body {
    void run(Directory dir) throws Exception;
  }

  public static void main(String[] args) throws Exception {
    String what = args[0];
    switch (what) {
      case "BKDWriter" -> check(what, null, FileClosesOracle::bkd);
      case "near-real-time readers" -> check(what, null, FileClosesOracle::nearRealTime);
      default -> {
        Codec codec = codec(what);
        for (boolean compound : new boolean[] {false, true}) {
          check(what + ", write, compound: " + compound, null, dir -> write(dir, codec, compound));
          Directory written = new ByteBuffersDirectory();
          write(written, codec, compound);
          check(what + ", read, compound: " + compound, written, FileClosesOracle::read);
        }
      }
    }
  }

  private static Codec codec(String what) {
    return switch (what) {
      case "Lucene104" -> new Lucene104Codec();
      case "SimpleText" -> Codec.forName(what);
      case "Lucene104HnswScalarQuantizedVectorsFormat" ->
          new Lucene104Codec() {
            @Override
            public KnnVectorsFormat getKnnVectorsFormatForField(String field) {
              return new Lucene104HnswScalarQuantizedVectorsFormat();
            }
          };
      default -> {
        // `BloomFilter` cannot write without a delegate.
        PostingsFormat format =
            what.equals("BloomFilter")
                ? new org.apache.lucene.codecs.bloom.BloomFilteringPostingsFormat(
                    PostingsFormat.forName("Lucene104"))
                : PostingsFormat.forName(what);
        yield new Lucene104Codec() {
          @Override
          public PostingsFormat getPostingsFormatForField(String field) {
            return format;
          }
        };
      }
    };
  }

  private static void check(String what, Directory written, Body body) throws Exception {
    Traced files = new Traced(inner(written), null);
    body.run(files);
    print(what, "no fault", files);
    for (int file = 0; file < files.opened.size(); file++) {
      long bytes = files.opened.get(file).bytes;
      if (bytes == 0) {
        continue;
      }
      TreeSet<Long> faults = new TreeSet<>(List.of(0L, bytes / 2, bytes - 1));
      if (files.opened.get(file).name.endsWith(".si")) {
        // The text of its random id has another length in every run.
        faults.remove(bytes - 1);
      }
      for (long at : faults) {
        String where = at == 0 ? "first" : at == bytes - 1 ? "last" : "middle";
        for (boolean unchecked : new boolean[] {false, true}) {
          Traced dir = new Traced(inner(written), new Fault(file, at, unchecked));
          try {
            body.run(dir);
          } catch (Throwable _) {
            // What is closed is what counts.
          }
          print(
              what,
              file
                  + " "
                  + files.opened.get(file).name
                  + ", "
                  + where
                  + " byte, "
                  + (unchecked ? "unchecked" : "error")
                  + ", raised: "
                  + dir.raised,
              dir);
        }
      }
    }
  }

  private static Directory inner(Directory written) {
    return written == null ? new ByteBuffersDirectory() : written;
  }

  private static void print(String what, String fault, Traced dir) {
    StringBuilder line = new StringBuilder(what + " | " + fault + " | " + dir.opened.size());
    for (int i = 0; i < dir.opened.size(); i++) {
      Opened file = dir.opened.get(i);
      if (file.closes != 1) {
        line.append(" | ").append(i).append(' ').append(file.name);
        line.append(" closed ").append(file.closes);
      }
    }
    System.out.println(line);
  }

  private static Document document(int i) {
    FieldType withVectors = new FieldType(TextField.TYPE_STORED);
    withVectors.setStoreTermVectors(true);
    withVectors.freeze();
    Document doc = new Document();
    doc.add(new StringField("id", Integer.toString(i), Field.Store.YES));
    doc.add(new Field("text", "common term" + i + " word" + i % 2, withVectors));
    doc.add(new StoredField("stored", "value " + i));
    doc.add(new NumericDocValuesField("numeric", i));
    byte[] letter = {(byte) ('a' + i)};
    doc.add(new SortedDocValuesField("sorted", new BytesRef(letter)));
    doc.add(new SortedSetDocValuesField("sorted_set", new BytesRef(letter)));
    doc.add(new LongPoint("point", i));
    doc.add(new KnnFloatVectorField("floats", new float[] {i, 1.0f - i}));
    doc.add(new KnnByteVectorField("bytes", new byte[] {(byte) i, 1}));
    return doc;
  }

  private static void write(Directory dir, Codec codec, boolean compound) throws Exception {
    IndexWriterConfig config = new IndexWriterConfig();
    config.setCodec(codec);
    config.setUseCompoundFile(compound);
    config.setMergePolicy(new LogDocMergePolicy());
    config.setMergeScheduler(new SerialMergeScheduler());
    IndexWriter writer = new IndexWriter(dir, config);
    rollbackOnFailure(
        writer,
        () -> {
          for (int segment = 0; segment < 2; segment++) {
            for (int i = 0; i < 3; i++) {
              writer.addDocument(document(segment * 3 + i));
            }
            writer.commit();
          }
          writer.deleteDocuments(new Term("id", "1"));
          writer.updateNumericDocValue(new Term("id", "2"), "numeric", 7L);
          writer.commit();
          writer.forceMerge(1);
          writer.close();
        });
  }

  private interface Action {
    void run() throws Exception;
  }

  private static void rollbackOnFailure(IndexWriter writer, Action action) throws Exception {
    try {
      action.run();
    } catch (Throwable t) {
      try {
        writer.rollback();
      } catch (Throwable suppressed) {
        t.addSuppressed(suppressed);
      }
      throw t;
    }
  }

  private static void read(Directory dir) throws IOException {
    try (DirectoryReader reader = DirectoryReader.open(dir)) {
      for (LeafReaderContext leaf : reader.leaves()) {
        leaf.reader().checkIntegrity();
      }
    }
  }

  private static void bkd(Directory dir) throws IOException {
    try (BKDWriter writer =
        new BKDWriter(200, dir, "bkd", new BKDConfig(2, 2, 4, 4), 0.0003, 200)) {
      for (int doc = 0; doc < 200; doc++) {
        byte[] packed =
            ByteBuffer.allocate(8).putInt(doc * 37 % 101).putInt(doc * 53 % 97).array();
        writer.add(packed, doc);
      }
      try (IndexOutput out = dir.createOutput("data", IOContext.DEFAULT)) {
        writer.finish(out, out, out).run();
      }
    }
  }

  private static void nearRealTime(Directory dir) throws Exception {
    IndexWriterConfig config = new IndexWriterConfig();
    config.setMergeScheduler(new SerialMergeScheduler());
    IndexWriter writer = new IndexWriter(dir, config);
    rollbackOnFailure(
        writer,
        () -> {
          for (int i = 0; i < 2; i++) {
            writer.addDocument(document(i));
            DirectoryReader.open(writer).close();
          }
          writer.close();
        });
  }

  /** The operation that reads or writes byte {@code at} of the {@code file}-th file fails. */
  private record Fault(int file, long at, boolean unchecked) {}

  private static final class Opened {
    final String name;
    long bytes;
    int closes;

    Opened(String name) {
      this.name = name;
    }
  }

  private static final class Traced extends FilterDirectory {
    final List<Opened> opened = new ArrayList<>();
    final Fault fault;
    boolean raised;

    Traced(Directory in, Fault fault) {
      super(in);
      this.fault = fault;
    }

    private int open(String name) {
      opened.add(new Opened(name));
      return opened.size() - 1;
    }

    /** Counts {@code length} bytes of {@code file}, and fails once at the byte of the fault. */
    private void operation(int file, int length) throws IOException {
      Opened traced = opened.get(file);
      long start = traced.bytes;
      traced.bytes += length;
      if (fault != null
          && raised == false
          && fault.file == file
          && start <= fault.at
          && fault.at < traced.bytes) {
        raised = true;
        if (fault.unchecked) {
          throw new RuntimeException("failing file");
        }
        throw new IOException("failing file");
      }
    }

    private IndexOutput output(IndexOutput out) {
      return new TracedOutput(out, open(out.getName()));
    }

    @Override
    public IndexOutput createOutput(String name, IOContext context) throws IOException {
      return output(in.createOutput(name, context));
    }

    @Override
    public IndexOutput createTempOutput(String prefix, String suffix, IOContext context)
        throws IOException {
      return output(in.createTempOutput(prefix, suffix, context));
    }

    @Override
    public IndexInput openInput(String name, IOContext context) throws IOException {
      IndexInput input = in.openInput(name, context);
      return new TracedInput(input, open(name), true);
    }

    private final class TracedOutput extends IndexOutput {
      private final IndexOutput out;
      private final int file;

      TracedOutput(IndexOutput out, int file) {
        super("traced " + out, out.getName());
        this.out = out;
        this.file = file;
      }

      @Override
      public void writeByte(byte b) throws IOException {
        operation(file, 1);
        out.writeByte(b);
      }

      @Override
      public void writeBytes(byte[] b, int offset, int length) throws IOException {
        operation(file, length);
        out.writeBytes(b, offset, length);
      }

      @Override
      public void close() throws IOException {
        opened.get(file).closes++;
        out.close();
      }

      @Override
      public long getFilePointer() {
        return out.getFilePointer();
      }

      @Override
      public long getChecksum() throws IOException {
        return out.getChecksum();
      }
    }

    private final class TracedInput extends IndexInput {
      private final IndexInput input;
      private final int file;
      private final boolean original;

      TracedInput(IndexInput input, int file, boolean original) {
        super("traced " + input);
        this.input = input;
        this.file = file;
        this.original = original;
      }

      @Override
      public byte readByte() throws IOException {
        operation(file, 1);
        return input.readByte();
      }

      @Override
      public void readBytes(byte[] b, int offset, int length) throws IOException {
        operation(file, length);
        input.readBytes(b, offset, length);
      }

      @Override
      public void close() throws IOException {
        if (original) {
          opened.get(file).closes++;
        }
        input.close();
      }

      @Override
      public long getFilePointer() {
        return input.getFilePointer();
      }

      @Override
      public void seek(long position) throws IOException {
        input.seek(position);
      }

      @Override
      public long length() {
        return input.length();
      }

      @Override
      public IndexInput slice(String description, long offset, long length) throws IOException {
        return new TracedInput(input.slice(description, offset, length), file, false);
      }

      @Override
      public IndexInput clone() {
        return new TracedInput(input.clone(), file, false);
      }
    }
  }
}
