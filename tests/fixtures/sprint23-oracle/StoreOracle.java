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

import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.Reader;
import java.nio.charset.Charset;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.List;
import java.util.stream.Collectors;
import org.apache.lucene.codecs.KnnVectorsFormat;
import org.apache.lucene.codecs.lucene104.Lucene104Codec;
import org.apache.lucene.codecs.lucene104.Lucene104HnswScalarQuantizedVectorsFormat;
import org.apache.lucene.util.quantization.QuantizedByteVectorValues.ScalarEncoding;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.FieldType;
import org.apache.lucene.document.KnnFloatVectorField;
import org.apache.lucene.document.NumericDocValuesField;
import org.apache.lucene.document.SortedNumericDocValuesField;
import org.apache.lucene.document.StoredField;
import org.apache.lucene.document.StringField;
import org.apache.lucene.index.CheckIndex;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.IndexOptions;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.IndexableField;
import org.apache.lucene.index.LogDocMergePolicy;
import org.apache.lucene.index.PostingsEnum;
import org.apache.lucene.index.SerialMergeScheduler;
import org.apache.lucene.index.Term;
import org.apache.lucene.index.TermsEnum;
import org.apache.lucene.index.VectorSimilarityFunction;
import org.apache.lucene.search.IndexSearcher;
import org.apache.lucene.search.KnnFloatVectorQuery;
import org.apache.lucene.search.TermQuery;
import org.apache.lucene.store.ByteArrayDataInput;
import org.apache.lucene.store.ByteBuffersDataOutput;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.ByteBuffersIndexInput;
import org.apache.lucene.store.ByteBuffersIndexOutput;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FSDirectory;
import org.apache.lucene.store.FilterDirectory;
import org.apache.lucene.store.FilterIndexInput;
import org.apache.lucene.store.IOContext;
import org.apache.lucene.store.IndexInput;
import org.apache.lucene.store.IndexOutput;
import org.apache.lucene.store.MMapDirectory;
import org.apache.lucene.store.RandomAccessInput;
import org.apache.lucene.store.ReadAdvice;
import org.apache.lucene.util.Accountable;
import org.apache.lucene.util.IOUtils;

/**
 * The Lucene side of {@code crates/rucene-test-framework/tests/store_lucene_1061_oracle.rs}: each
 * mode performs the calls the Rust side performs, drawn from the same generator, and prints what
 * every one of them returned or threw.
 */
public class StoreOracle {

  /** The generator both sides draw from. */
  static final class Draws {
    private long state;

    Draws(long seed) {
      state = seed;
    }

    int next(int bound) {
      state = state * 6364136223846793005L + 1442695040888963407L;
      return (int) ((state >>> 33) % bound);
    }
  }

  interface Call {
    Object run() throws Exception;
  }

  static final StringBuilder OUT = new StringBuilder();

  static String outcome(Call call) {
    try {
      return String.valueOf(call.run());
    } catch (Throwable t) {
      return t.getClass().getName() + ": " + t.getMessage();
    }
  }

  static void line(String s) {
    OUT.append(s).append('\n');
  }

  public static void main(String[] args) throws Exception {
    switch (args[0]) {
      case "array" -> array();
      case "buffers" -> buffers();
      case "descriptions" -> descriptions();
      case "decode" -> decode();
      case "ram" -> ram();
      case "hints" -> hints(Boolean.parseBoolean(args[1]));
      case "write" -> write(Path.of(args[1]));
      case "check" -> check(Path.of(args[1]));
      default -> throw new IllegalArgumentException(args[0]);
    }
    System.out.print(OUT);
  }

  static void array() {
    Draws draws = new Draws(42);
    for (int round = 0; round < 400; round++) {
      byte[] bytes = new byte[draws.next(24)];
      for (int i = 0; i < bytes.length; i++) {
        bytes[i] = (byte) draws.next(256);
      }
      ByteArrayDataInput in = new ByteArrayDataInput(bytes);
      line("round " + round + " " + bytes.length);
      for (int op = 0; op < 12; op++) {
        int kind = draws.next(8);
        int n = draws.next(12);
        String result =
            outcome(
                () ->
                    switch (kind) {
                      case 0 -> in.readByte();
                      case 1 -> in.readShort();
                      case 2 -> in.readInt();
                      case 3 -> in.readLong();
                      case 4 -> in.readVInt();
                      case 5 -> in.readVLong();
                      case 6 -> {
                        byte[] dst = new byte[n];
                        in.readBytes(dst, 0, n);
                        yield Arrays.toString(dst);
                      }
                      default -> {
                        in.skipBytes(n);
                        yield "skipped";
                      }
                    });
        line(kind + " " + n + " " + result + " @" + in.getPosition());
      }
    }
  }

  /** The bytes of a stream position. */
  static byte at(int i) {
    return (byte) (i * 7 + (i >> 5));
  }

  static ByteBuffersDataOutput filled(int bits, int length) throws IOException {
    ByteBuffersDataOutput out =
        new ByteBuffersDataOutput(
            bits,
            bits,
            ByteBuffersDataOutput.ALLOCATE_BB_ON_HEAP,
            ByteBuffersDataOutput.NO_REUSE);
    byte[] bytes = new byte[length];
    for (int i = 0; i < length; i++) {
      bytes[i] = at(i);
    }
    out.writeBytes(bytes, 0, length);
    return out;
  }

  static void buffers() throws IOException {
    Draws draws = new Draws(4711);
    for (int round = 0; round < 1500; round++) {
      int length = 1 + draws.next(70);
      IndexInput whole =
          new ByteBuffersIndexInput(filled(4, length).toDataInput(), "whole");
      int from = draws.next(length + 1);
      int len = draws.next(length - from + 1);
      boolean sliced = draws.next(3) != 0;
      IndexInput in = sliced ? whole.slice("s", from, len) : whole;
      RandomAccessInput random = (RandomAccessInput) in;
      line("round " + round + " " + length + " " + sliced + " " + from + " " + len);
      for (int op = 0; op < 14; op++) {
        int kind = draws.next(13);
        // mostly around the stream, sometimes well outside of it
        long pos = draws.next(100) - 20;
        int n = draws.next(40);
        byte[] dst = new byte[n];
        float[] floats = new float[n / 4];
        long[] longs = new long[n / 8];
        String result =
            outcome(
                () -> {
                  switch (kind) {
                    case 0:
                      return in.readByte();
                    case 1:
                      return in.readShort();
                    case 2:
                      return in.readInt();
                    case 3:
                      return in.readLong();
                    case 4:
                      in.readBytes(dst, 0, n);
                      return "read";
                    case 5:
                      in.readFloats(floats, 0, floats.length);
                      return "read";
                    case 6:
                      in.readLongs(longs, 0, longs.length);
                      return "read";
                    case 7:
                      in.seek(pos);
                      return "sought";
                    case 8:
                      return random.readByte(pos);
                    case 9:
                      return random.readShort(pos);
                    case 10:
                      return random.readInt(pos);
                    case 11:
                      return random.readLong(pos);
                    default:
                      random.readBytes(pos, dst, 0, n);
                      return "read";
                  }
                });
        String values = "";
        if (kind == 4 || kind == 12) {
          values = Arrays.toString(dst);
        } else if (kind == 5) {
          int[] bits = new int[floats.length];
          for (int i = 0; i < bits.length; i++) {
            bits[i] = Float.floatToRawIntBits(floats[i]);
          }
          values = Arrays.toString(bits);
        } else if (kind == 6) {
          values = Arrays.toString(longs);
        }
        line(kind + " " + pos + " " + n + " " + result + " " + values + " @" + in.getFilePointer());
      }
    }
  }

  static void descriptions() throws IOException {
    IndexInput whole = new ByteBuffersIndexInput(filled(4, 50).toDataInput(), "whole");
    line(String.valueOf(whole));
    line(String.valueOf(whole.slice("part", 3, 20)));
    RandomAccessInput random = whole.randomAccessSlice(3, 20);
    line(String.valueOf(random));
    line(String.valueOf(((IndexInput) random).randomAccessSlice(1, 2)));
    line(outcome(() -> whole.randomAccessSlice(40, 20)));
    IndexInput clone = whole.clone();
    whole.close();
    line(outcome(whole::getFilePointer));
    line(outcome(whole::length));
    line(outcome(() -> whole.randomAccessSlice(0, 1)));
    line(outcome(whole::readByte));
    line(outcome(clone::readByte));

    ByteBuffersIndexOutput out =
        new ByteBuffersIndexOutput(new ByteBuffersDataOutput(), "described", "named");
    out.writeInt(3);
    line(outcome(out::getFilePointer));
    line(outcome(out::getChecksum));
    out.close();
    line(outcome(out::getFilePointer));
    line(outcome(out::getChecksum));
    line(
        outcome(
            () -> {
              out.writeByte((byte) 1);
              return "written";
            }));
  }

  static final String[] CHARSETS = {
    "UTF-8", "US-ASCII", "ISO-8859-1", "UTF-16", "UTF-16BE", "UTF-16LE", "latin1", "utf8"
  };

  /** Bytes that start, continue and break sequences. */
  static final int[] ALPHABET = {
    0x41, 0x62, 0x00, 0x7F, 0x80, 0xBF, 0xC0, 0xC2, 0xE0, 0xA0, 0xED, 0x9F, 0xEF, 0xF0, 0x90, 0xF4,
    0x8F, 0xF5, 0xFF, 0xFE, 0xD8, 0xDC
  };

  static void decode() {
    Draws draws = new Draws(815);
    for (int round = 0; round < 6000; round++) {
      String name = CHARSETS[draws.next(CHARSETS.length)];
      byte[] bytes;
      if (draws.next(2) == 0) {
        bytes = new byte[draws.next(9)];
        for (int i = 0; i < bytes.length; i++) {
          bytes[i] = (byte) ALPHABET[draws.next(ALPHABET.length)];
        }
      } else {
        String text = "a\u00e9\u20ac\ud83d\ude00z".substring(0, new int[] {0, 1, 2, 3, 5, 6}[draws.next(6)]);
        bytes = text.getBytes(Charset.forName(name));
        bytes = Arrays.copyOf(bytes, bytes.length - Math.min(bytes.length, draws.next(3)));
      }
      int window = new int[] {1, 2, 3, 64, 9000}[draws.next(5)];
      Reader in = IOUtils.getDecodingReader(new ByteArrayInputStream(bytes), Charset.forName(name));
      line(name + " " + Arrays.toString(bytes) + " " + window);
      for (int i = 0; i < 12; i++) {
        String read =
            outcome(
                () -> {
                  char[] chars = new char[window];
                  int n = in.read(chars, 0, window);
                  return n == -1
                      ? "end"
                      : new String(chars, 0, n)
                          .chars()
                          .mapToObj(Integer::toHexString)
                          .collect(Collectors.joining(","));
                });
        line(read);
        if (read.equals("end") || read.contains("Exception")) {
          break;
        }
      }
    }
    for (String name : List.of("no-such-charset", "bad name!", "")) {
      line(outcome(() -> Charset.forName(name)));
    }
  }

  static void ram() {
    for (int size : new int[] {1, 2, 3, 5, 100, 1000}) {
      long[] values = new long[size];
      for (int i = 0; i < size; i++) {
        values[i] = i * 3L;
      }
      for (String field : List.of("f", "a longer field name", "\u00e9\u20ac")) {
        Object query = SortedNumericDocValuesField.newSlowSetQuery(field, values.clone());
        line(
            size
                + " "
                + (query instanceof Accountable accountable
                    ? String.valueOf(accountable.ramBytesUsed())
                    : "not accountable"));
      }
    }
  }

  static String render(IOContext context) {
    return context.context()
        + "["
        + context.hints().stream()
            .map(h -> h.getClass().getSimpleName() + "." + h)
            .sorted()
            .collect(Collectors.joining(","))
        + "]";
  }

  static final class RecordingInput extends FilterIndexInput {
    private final String name;
    private final IOContext context;

    RecordingInput(IndexInput in, String name, IOContext context) {
      super("Recording(" + name + ")", in);
      this.name = name;
      this.context = context;
    }

    @Override
    public boolean isEfficientFor(IOContext other) {
      ReadAdvice advice = MMapDirectory.ADVISE_BY_CONTEXT.apply(name, context).orElseThrow();
      ReadAdvice otherAdvice = MMapDirectory.ADVISE_BY_CONTEXT.apply(name, other).orElseThrow();
      return advice == ReadAdvice.NORMAL
          || otherAdvice == ReadAdvice.NORMAL
          || advice == otherAdvice;
    }

    @Override
    public IndexInput clone() {
      return new RecordingInput(in.clone(), name, context);
    }

    @Override
    public IndexInput slice(String sliceDescription, long offset, long length) throws IOException {
      return new RecordingInput(in.slice(sliceDescription, offset, length), name, context);
    }
  }

  /** Prints every open and create, and advises its inputs by their context. */
  static final class RecordingDirectory extends FilterDirectory {
    RecordingDirectory(Directory in) {
      super(in);
    }

    @Override
    public IndexInput openInput(String name, IOContext context) throws IOException {
      line("open " + name + " " + render(context));
      return new RecordingInput(super.openInput(name, context), name, context);
    }

    @Override
    public IndexOutput createOutput(String name, IOContext context) throws IOException {
      line("create " + name + " " + render(context));
      return super.createOutput(name, context);
    }

    @Override
    public IndexOutput createTempOutput(String prefix, String suffix, IOContext context)
        throws IOException {
      IndexOutput out = super.createTempOutput(prefix, suffix, context);
      line("temp " + out.getName() + " " + render(context));
      return out;
    }
  }

  static Document document(int id) {
    Document doc = new Document();
    doc.add(new StringField("id", Integer.toString(id), Field.Store.YES));
    doc.add(new StoredField("stored", "value " + id));
    FieldType text = new FieldType();
    text.setIndexOptions(IndexOptions.DOCS_AND_FREQS_AND_POSITIONS);
    text.setTokenized(true);
    text.setStoreTermVectors(true);
    text.setStoreTermVectorPositions(true);
    doc.add(new Field("text", "some words " + id, text));
    doc.add(new NumericDocValuesField("dv", id));
    float[] vector = new float[8];
    for (int d = 0; d < vector.length; d++) {
      vector[d] = (id * 31 + d * 7) % 97 + 1;
    }
    doc.add(new KnnFloatVectorField("vector", vector, VectorSimilarityFunction.EUCLIDEAN));
    return doc;
  }

  static void hints(boolean compound) throws IOException {
    KnnVectorsFormat vectors =
        new Lucene104HnswScalarQuantizedVectorsFormat(
            ScalarEncoding.SINGLE_BIT_QUERY_NIBBLE, 16, 100, 1, null, 0);
    IndexWriterConfig config = new IndexWriterConfig();
    config.setCodec(
        new Lucene104Codec() {
          @Override
          public KnnVectorsFormat getKnnVectorsFormatForField(String field) {
            return vectors;
          }
        });
    config.setUseCompoundFile(compound);
    LogDocMergePolicy policy = new LogDocMergePolicy();
    policy.setNoCFSRatio(compound ? 1.0 : 0.0);
    config.setMergePolicy(policy);
    config.setMergeScheduler(new SerialMergeScheduler());
    try (Directory dir = new RecordingDirectory(new ByteBuffersDirectory())) {
      try (IndexWriter writer = new IndexWriter(dir, config)) {
        line("# index");
        for (int segment = 0; segment < 2; segment++) {
          for (int i = 0; i < 20; i++) {
            writer.addDocument(document(segment * 20 + i));
          }
          writer.commit();
        }
        line("# near real time");
        DirectoryReader near = DirectoryReader.open(writer);
        line("# merge");
        writer.forceMerge(1);
        near.close();
        line("# commit");
        writer.commit();
      }
      line("# search");
      try (DirectoryReader reader = DirectoryReader.open(dir)) {
        IndexSearcher searcher = new IndexSearcher(reader);
        long hits = searcher.count(new TermQuery(new Term("text", "words")));
        hits +=
            searcher.search(new KnnFloatVectorQuery("vector", new float[] {1, 2, 3, 4, 5, 6, 7, 8}, 5), 5)
                .scoreDocs
                .length;
        line("hits " + hits);
        line(reader.storedFields().document(3).get("stored"));
        line("vectors " + (reader.termVectors().get(3) != null));
      }
    }
  }

  /** A document with every stored type, now and then larger than a chunk, and term vectors. */
  static Document rich(int id) {
    Document doc = new Document();
    doc.add(new StringField("id", Integer.toString(id), Field.Store.YES));
    doc.add(new StoredField("int", id * 1000 - 5000));
    doc.add(new StoredField("long", id * 86400000L * 7 - 3));
    doc.add(new StoredField("float", id * 0.5f - 3));
    doc.add(new StoredField("double", id / 3.0));
    byte[] bytes = new byte[id % 50];
    for (int i = 0; i < bytes.length; i++) {
      bytes[i] = at(i + id);
    }
    doc.add(new StoredField("bytes", bytes));
    if (id % 40 == 7) {
      doc.add(new StoredField("big", ("block " + id + " ").repeat(20000)));
    }
    FieldType text = new FieldType();
    text.setIndexOptions(IndexOptions.DOCS_AND_FREQS_AND_POSITIONS);
    text.setTokenized(true);
    text.setStoreTermVectors(true);
    text.setStoreTermVectorPositions(true);
    text.setStoreTermVectorOffsets(true);
    doc.add(new Field("text", "one two one word" + id % 5 + " " + "tail ".repeat(id % 9), text));
    return doc;
  }

  /** Writes an index of three segments, the first one merged with deletions. */
  static void write(Path path) throws IOException {
    IndexWriterConfig config = new IndexWriterConfig();
    config.setUseCompoundFile(false);
    LogDocMergePolicy policy = new LogDocMergePolicy();
    policy.setNoCFSRatio(0.0);
    config.setMergePolicy(policy);
    config.setMergeScheduler(new SerialMergeScheduler());
    try (Directory dir = FSDirectory.open(path);
        IndexWriter writer = new IndexWriter(dir, config)) {
      for (int id = 0; id < 400; id++) {
        writer.addDocument(rich(id));
        if (id % 100 == 99) {
          writer.commit();
        }
      }
      for (int id = 0; id < 200; id += 11) {
        writer.deleteDocuments(new Term("id", Integer.toString(id)));
      }
      writer.forceMerge(1);
      for (int id = 400; id < 500; id++) {
        writer.addDocument(rich(id));
      }
      writer.commit();
    }
  }

  /** The stored fields and term vectors of every document. */
  static void dump(Directory dir) throws IOException {
    try (DirectoryReader reader = DirectoryReader.open(dir)) {
      line("documents " + reader.numDocs() + " of " + reader.maxDoc());
      for (int doc = 0; doc < reader.maxDoc(); doc++) {
        for (IndexableField field : reader.storedFields().document(doc).getFields()) {
          String value;
          if (field.binaryValue() != null) {
            value = field.binaryValue().toString();
          } else if (field.numericValue() instanceof Float f) {
            value = "float " + Float.floatToRawIntBits(f);
          } else if (field.numericValue() instanceof Double d) {
            value = "double " + Double.doubleToRawLongBits(d);
          } else if (field.numericValue() != null) {
            value = field.numericValue().toString();
          } else {
            value = field.stringValue().length() + " " + field.stringValue().hashCode();
          }
          line(doc + " " + field.name() + " " + value);
        }
        TermsEnum terms = reader.termVectors().get(doc, "text").iterator();
        while (terms.next() != null) {
          PostingsEnum postings = terms.postings(null, PostingsEnum.ALL);
          postings.nextDoc();
          StringBuilder positions = new StringBuilder();
          for (int i = 0; i < postings.freq(); i++) {
            positions.append(' ').append(postings.nextPosition());
            positions.append(':').append(postings.startOffset());
            positions.append('-').append(postings.endOffset());
          }
          line(doc + " " + terms.term().utf8ToString() + positions);
        }
      }
    }
  }

  /** CheckIndex at its deepest level over an index, then its documents. */
  static void check(Path path) throws IOException {
    try (Directory dir = FSDirectory.open(path)) {
      try (CheckIndex checker = new CheckIndex(dir)) {
        checker.setLevel(CheckIndex.Level.MIN_LEVEL_FOR_SLOW_CHECKS);
        CheckIndex.Status status = checker.checkIndex();
        line("clean " + status.clean);
      }
      dump(dir);
    }
  }
}
