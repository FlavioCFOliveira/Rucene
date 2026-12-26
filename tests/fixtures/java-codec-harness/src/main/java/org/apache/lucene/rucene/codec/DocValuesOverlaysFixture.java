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
package org.apache.lucene.rucene.codec;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HexFormat;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import java.util.TreeSet;
import org.apache.lucene.analysis.TokenStream;
import org.apache.lucene.analysis.tokenattributes.CharTermAttribute;
import org.apache.lucene.analysis.tokenattributes.OffsetAttribute;
import org.apache.lucene.analysis.tokenattributes.PayloadAttribute;
import org.apache.lucene.codecs.Codec;
import org.apache.lucene.codecs.KnnVectorsFormat;
import org.apache.lucene.codecs.lucene104.Lucene104Codec;
import org.apache.lucene.codecs.lucene104.Lucene104HnswScalarQuantizedVectorsFormat;
import org.apache.lucene.document.BinaryDocValuesField;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.DoublePoint;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.FieldType;
import org.apache.lucene.document.FloatPoint;
import org.apache.lucene.document.IntPoint;
import org.apache.lucene.document.KnnByteVectorField;
import org.apache.lucene.document.KnnFloatVectorField;
import org.apache.lucene.document.LongPoint;
import org.apache.lucene.document.NumericDocValuesField;
import org.apache.lucene.document.SortedDocValuesField;
import org.apache.lucene.document.SortedNumericDocValuesField;
import org.apache.lucene.document.SortedSetDocValuesField;
import org.apache.lucene.document.StoredField;
import org.apache.lucene.document.StringField;
import org.apache.lucene.index.BinaryDocValues;
import org.apache.lucene.index.ByteVectorValues;
import org.apache.lucene.index.CheckIndex;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.DocValuesSkipper;
import org.apache.lucene.index.FieldInfo;
import org.apache.lucene.index.FieldInvertState;
import org.apache.lucene.index.Fields;
import org.apache.lucene.index.FloatVectorValues;
import org.apache.lucene.index.IndexOptions;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.IndexableField;
import org.apache.lucene.index.KnnVectorValues;
import org.apache.lucene.index.LeafReader;
import org.apache.lucene.index.LeafReaderContext;
import org.apache.lucene.index.LogDocMergePolicy;
import org.apache.lucene.index.NoMergePolicy;
import org.apache.lucene.index.NumericDocValues;
import org.apache.lucene.index.PointValues;
import org.apache.lucene.index.PostingsEnum;
import org.apache.lucene.index.SegmentCommitInfo;
import org.apache.lucene.index.SegmentInfo;
import org.apache.lucene.index.SegmentInfos;
import org.apache.lucene.index.SerialMergeScheduler;
import org.apache.lucene.index.SortedDocValues;
import org.apache.lucene.index.SortedNumericDocValues;
import org.apache.lucene.index.SortedSetDocValues;
import org.apache.lucene.index.Term;
import org.apache.lucene.index.Terms;
import org.apache.lucene.index.TermsEnum;
import org.apache.lucene.index.TieredMergePolicy;
import org.apache.lucene.index.VectorEncoding;
import org.apache.lucene.index.VectorSimilarityFunction;
import org.apache.lucene.search.DocIdSetIterator;
import org.apache.lucene.search.IndexSearcher;
import org.apache.lucene.search.KnnByteVectorQuery;
import org.apache.lucene.search.KnnFloatVectorQuery;
import org.apache.lucene.search.Query;
import org.apache.lucene.search.ScoreDoc;
import org.apache.lucene.search.Sort;
import org.apache.lucene.search.SortField;
import org.apache.lucene.search.similarities.BM25Similarity;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FSDirectory;
import org.apache.lucene.util.Bits;
import org.apache.lucene.util.BytesRef;

/**
 * Oracle for incremental doc-values updates, their files and the {@code segments_N} that lists
 * them, and for whole indexes of every field kind ({@code index_interop.rs}).
 *
 * <p>Usage: {@code java -cp lucene-core-VERSION.jar DocValuesOverlaysFixture.java MODE ...}:
 *
 * <ul>
 *   <li>{@code write <case-dir>...} runs, for each case, the operations of its file {@code ops},
 *       one per line, with an {@code IndexWriter} over its directory {@code index}. After every
 *       {@code commit} it copies the index to {@code snapshots/<n>} and prints the ids and the
 *       state of the commit.
 *   <li>{@code dump <index-dir>...} runs {@code CheckIndex} at {@code Level.MAX_VALUE} and prints
 *       every document of the latest commit.
 * </ul>
 *
 * <p>Operations, whose values hold no space:
 *
 * <pre>
 *   overlays N | merges | badsim FIELD     settings, before the first other operation
 *   tiered                                 a TieredMergePolicy, where merges is a LogDocMergePolicy
 *   cfs                                    compound files, for flushes and merges
 *   codec speed|compression                the default codec in one stored-fields mode, with the
 *                                          vector fields named q... scalar-quantized
 *   sort FIELD                             index sort: numeric, reversed
 *   soft FIELD | parent FIELD              the soft-deletes field, the parent field
 *   doc ID GROUP FIELD:TYPE:VALUE...       TYPE: N numeric, B binary, S sorted-numeric (1,2,3),
 *                                          O sorted, T sorted-set (a,b), X text (words joined by _)
 *                                          XO text with offsets; XP text with offsets and
 *                                          payloads (word|payload); NK, SK, OK, TK: N, S, O, T with a
 *                                          skip index; PI, PL, PF, PD points (dimensions 1,2);
 *                                          VF, VB float and byte vectors; HI, HL, HF, HD, HB stored
 *                                          numbers and bytes
 *   softupdate FIELD:TEXT SOFTFIELD ID GROUP FIELD:TYPE:VALUE...
 *   un|us FIELD:TEXT DVFIELD LONG          update a numeric / sorted-numeric value
 *   ub FIELD:TEXT DVFIELD TEXT             update a binary value
 *   rn|rb|rs FIELD:TEXT DVFIELD            remove a value (updateDocValues without a value)
 *   try DOC DVFIELD:LONG...                tryUpdateDocValue over a near-real-time reader
 *   del FIELD:TEXT | merge N | commit
 * </pre>
 *
 * The members new in 10.6.1 are called by reflection, so the program also runs on 10.5.0.
 */
public final class DocValuesOverlaysFixture {

  private DocValuesOverlaysFixture() {}

  public static void main(String[] args) throws Exception {
    PrintStream out = new PrintStream(System.out, false, StandardCharsets.UTF_8);
    switch (args[0]) {
      case "write" -> {
        for (int i = 1; i < args.length; i++) {
          Path path = Paths.get(args[i]);
          out.println("case " + i);
          write(out, path.resolve("index"), path.resolve("ops"), path.resolve("snapshots"));
        }
      }
      case "dump" -> {
        for (int i = 1; i < args.length; i++) {
          out.println("case " + i);
          dump(out, Paths.get(args[i]));
        }
      }
      default -> throw new IllegalArgumentException(args[0]);
    }
    out.flush();
  }

  static final FieldType TEXT = new FieldType();
  static final FieldType TEXT_OFFSETS;
  static final FieldType TEXT_PAYLOADS;

  static {
    TEXT.setIndexOptions(IndexOptions.DOCS_AND_FREQS_AND_POSITIONS);
    TEXT.setTokenized(true);
    TEXT.setStored(true);
    TEXT.setStoreTermVectors(true);
    TEXT.setStoreTermVectorPositions(true);
    TEXT.freeze();
    TEXT_OFFSETS = new FieldType(TEXT);
    TEXT_OFFSETS.setIndexOptions(IndexOptions.DOCS_AND_FREQS_AND_POSITIONS_AND_OFFSETS);
    TEXT_OFFSETS.setStoreTermVectorOffsets(true);
    TEXT_OFFSETS.freeze();
    TEXT_PAYLOADS = new FieldType(TEXT_OFFSETS);
    TEXT_PAYLOADS.setStored(false);
    TEXT_PAYLOADS.setStoreTermVectorPayloads(true);
    TEXT_PAYLOADS.freeze();
  }

  static void write(PrintStream out, Path index, Path opsFile, Path snapshots) throws Exception {
    List<String> ops = Files.readAllLines(opsFile);
    IndexWriterConfig config = new IndexWriterConfig();
    config.setUseCompoundFile(false);
    config.setMergePolicy(NoMergePolicy.INSTANCE);
    config.setMergeScheduler(new SerialMergeScheduler());
    int at = 0;
    LogDocMergePolicy merges = null;
    TieredMergePolicy tiered = null;
    boolean cfs = false;
    for (; at < ops.size(); at++) {
      String[] op = ops.get(at).split(" ");
      if (op[0].equals("cfs")) {
        cfs = true;
      } else if (op[0].equals("codec")) {
        config.setCodec(codec(op[1]));
      } else if (op[0].equals("sort")) {
        config.setIndexSort(new Sort(new SortField(op[1], SortField.Type.LONG, true)));
      } else if (op[0].equals("parent")) {
        config.setParentField(op[1]);
      } else if (op[0].equals("soft")) {
        config.setSoftDeletesField(op[1]);
      } else if (op[0].equals("overlays")) {
        IndexWriterConfig.class
            .getMethod("setMaxDocValuesOverlays", int.class)
            .invoke(config, Integer.parseInt(op[1]));
      } else if (op[0].equals("merges")) {
        merges = new LogDocMergePolicy();
      } else if (op[0].equals("tiered")) {
        tiered = new TieredMergePolicy();
      } else if (op[0].equals("badsim")) {
        config.setSimilarity(new BadSimilarity(op[1]));
      } else {
        break;
      }
    }
    config.setUseCompoundFile(cfs);
    if (merges != null) {
      merges.setNoCFSRatio(cfs ? 1 : 0);
      config.setMergePolicy(merges);
    }
    if (tiered != null) {
      tiered.setNoCFSRatio(cfs ? 1 : 0);
      config.setMergePolicy(tiered);
    }
    int commits = 0;
    try (FSDirectory dir = FSDirectory.open(index);
        IndexWriter writer = new IndexWriter(dir, config)) {
      for (; at < ops.size(); at++) {
        String[] op = ops.get(at).split(" ");
        try {
          run(writer, op);
        } catch (IllegalArgumentException | IllegalStateException e) {
          out.println("error " + at + " " + e.getClass().getName() + ": " + e.getMessage());
        }
        if (op[0].equals("commit")) {
          Path snapshot = snapshots.resolve(Integer.toString(commits));
          Files.createDirectories(snapshot);
          for (String file : dir.listAll()) {
            if (file.equals("write.lock") == false) {
              Files.copy(index.resolve(file), snapshot.resolve(file));
            }
          }
          state(out, commits++, snapshot);
        }
      }
    }
  }

  static Codec codec(String mode) {
    KnnVectorsFormat quantized = new Lucene104HnswScalarQuantizedVectorsFormat();
    return new Lucene104Codec(
        mode.equals("speed") ? Lucene104Codec.Mode.BEST_SPEED : Lucene104Codec.Mode.BEST_COMPRESSION) {
      @Override
      public KnnVectorsFormat getKnnVectorsFormatForField(String field) {
        return field.startsWith("q") ? quantized : super.getKnnVectorsFormatForField(field);
      }
    };
  }

  /** A BM25 similarity that answers the invalid norm 0 for one field. */
  static final class BadSimilarity extends org.apache.lucene.search.similarities.Similarity {
    private final BM25Similarity in = new BM25Similarity();
    private final String field;

    BadSimilarity(String field) {
      this.field = field;
    }

    @Override
    public long computeNorm(FieldInvertState state) {
      return state.getName().equals(field) ? 0 : in.computeNorm(state);
    }

    @Override
    public SimScorer scorer(
        float boost,
        org.apache.lucene.search.CollectionStatistics collectionStats,
        org.apache.lucene.search.TermStatistics... termStats) {
      return in.scorer(boost, collectionStats, termStats);
    }

    @Override
    public String toString() {
      return "BadSimilarity";
    }
  }

  static Term term(String text) {
    int colon = text.indexOf(':');
    return new Term(text.substring(0, colon), text.substring(colon + 1));
  }

  static void run(IndexWriter writer, String[] op) throws Exception {
    switch (op[0]) {
      case "doc" -> writer.addDocument(document(op));
      case "softupdate" ->
          writer.softUpdateDocument(
              term(op[1]),
              document(Arrays.copyOfRange(op, 2, op.length)),
              new NumericDocValuesField(op[2], 1));
      case "un" -> writer.updateNumericDocValue(term(op[1]), op[2], Long.parseLong(op[3]));
      case "ub" -> writer.updateBinaryDocValue(term(op[1]), op[2], new BytesRef(op[3]));
      case "try" -> {
        Field[] fields = new Field[op.length - 2];
        for (int i = 2; i < op.length; i++) {
          String[] f = op[i].split(":", 2);
          fields[i - 2] = new NumericDocValuesField(f[0], Long.parseLong(f[1]));
        }
        try (DirectoryReader reader = DirectoryReader.open(writer)) {
          if (writer.tryUpdateDocValue(reader, Integer.parseInt(op[1]), fields) < 0) {
            throw new AssertionError("the document was merged away");
          }
        }
      }
      case "us" -> {
        try {
          IndexWriter.class
              .getMethod("updateSortedNumericDocValue", Term.class, String.class, long.class)
              .invoke(writer, term(op[1]), op[2], Long.parseLong(op[3]));
        } catch (java.lang.reflect.InvocationTargetException e) {
          if (e.getCause() instanceof RuntimeException r) {
            throw r;
          }
          throw e;
        }
      }
      case "rn" -> writer.updateDocValues(term(op[1]), new NumericDocValuesField(op[2], (Long) null));
      case "rb" -> writer.updateDocValues(term(op[1]), new BinaryDocValuesField(op[2], null));
      case "rs" -> writer.updateDocValues(term(op[1]), new NullSortedNumeric(op[2]));
      case "del" -> writer.deleteDocuments(term(op[1]));
      case "merge" -> writer.forceMerge(Integer.parseInt(op[1]));
      case "commit" -> writer.commit();
      default -> throw new AssertionError(op[0]);
    }
  }

  /** A sorted-numeric doc-values field without a value. */
  static final class NullSortedNumeric extends Field {
    NullSortedNumeric(String name) {
      super(name, SortedNumericDocValuesField.TYPE);
    }
  }

  static Document document(String[] op) {
    Document doc = new Document();
    doc.add(new StringField("id", op[1], Field.Store.YES));
    doc.add(new StringField("grp", op[2], Field.Store.NO));
    for (int i = 3; i < op.length; i++) {
      String[] parts = op[i].split(":", 3);
      String name = parts[0];
      String value = parts[2];
      switch (parts[1]) {
        case "N" -> doc.add(new NumericDocValuesField(name, Long.parseLong(value)));
        case "B" -> doc.add(new BinaryDocValuesField(name, new BytesRef(value)));
        case "S" -> {
          for (String v : value.split(",")) {
            doc.add(new SortedNumericDocValuesField(name, Long.parseLong(v)));
          }
        }
        case "O" -> doc.add(new SortedDocValuesField(name, new BytesRef(value)));
        case "T" -> {
          for (String v : value.split(",")) {
            doc.add(new SortedSetDocValuesField(name, new BytesRef(v)));
          }
        }
        case "X" -> doc.add(new Field(name, value.replace('_', ' '), TEXT));
        case "XO" -> doc.add(new Field(name, value.replace('_', ' '), TEXT_OFFSETS));
        case "XP" -> doc.add(new Field(name, new ScriptedTokenStream(value), TEXT_PAYLOADS));
        case "NK" -> doc.add(NumericDocValuesField.indexedField(name, Long.parseLong(value)));
        case "SK" -> {
          for (String v : value.split(",")) {
            doc.add(SortedNumericDocValuesField.indexedField(name, Long.parseLong(v)));
          }
        }
        case "OK" -> doc.add(SortedDocValuesField.indexedField(name, new BytesRef(value)));
        case "TK" -> {
          for (String v : value.split(",")) {
            doc.add(SortedSetDocValuesField.indexedField(name, new BytesRef(v)));
          }
        }
        case "PI" ->
            doc.add(
                new IntPoint(
                    name, Arrays.stream(value.split(",")).mapToInt(Integer::parseInt).toArray()));
        case "PL" ->
            doc.add(
                new LongPoint(
                    name, Arrays.stream(value.split(",")).mapToLong(Long::parseLong).toArray()));
        case "PF" -> doc.add(new FloatPoint(name, floats(value)));
        case "PD" ->
            doc.add(
                new DoublePoint(
                    name,
                    Arrays.stream(value.split(",")).mapToDouble(Double::parseDouble).toArray()));
        case "VF" ->
            doc.add(
                new KnnFloatVectorField(name, floats(value), VectorSimilarityFunction.EUCLIDEAN));
        case "VB" -> {
          String[] v = value.split(",");
          byte[] vector = new byte[v.length];
          for (int d = 0; d < v.length; d++) {
            vector[d] = Byte.parseByte(v[d]);
          }
          doc.add(new KnnByteVectorField(name, vector, VectorSimilarityFunction.EUCLIDEAN));
        }
        case "HI" -> doc.add(new StoredField(name, Integer.parseInt(value)));
        case "HL" -> doc.add(new StoredField(name, Long.parseLong(value)));
        case "HF" -> doc.add(new StoredField(name, Float.parseFloat(value)));
        case "HD" -> doc.add(new StoredField(name, Double.parseDouble(value)));
        case "HB" -> doc.add(new StoredField(name, new BytesRef(value)));
        default -> throw new AssertionError(parts[1]);
      }
    }
    return doc;
  }

  /** The words of a text, joined by {@code _}, each with the payload behind its {@code |}. */
  static final class ScriptedTokenStream extends TokenStream {
    private final String[] words;
    private final CharTermAttribute termAtt = addAttribute(CharTermAttribute.class);
    private final OffsetAttribute offsetAtt = addAttribute(OffsetAttribute.class);
    private final PayloadAttribute payloadAtt = addAttribute(PayloadAttribute.class);
    private int upto;
    private int start;

    ScriptedTokenStream(String text) {
      this.words = text.split("_");
    }

    @Override
    public boolean incrementToken() {
      if (upto == words.length) {
        return false;
      }
      clearAttributes();
      String[] word = words[upto++].split("\\|");
      termAtt.append(word[0]);
      offsetAtt.setOffset(start, start + word[0].length());
      payloadAtt.setPayload(word.length == 1 ? null : new BytesRef(word[1]));
      start += word[0].length() + 1;
      return true;
    }

    @Override
    public void reset() throws IOException {
      super.reset();
      upto = 0;
      start = 0;
    }

    @Override
    public void end() throws IOException {
      super.end();
      offsetAtt.setOffset(start - 1, start - 1);
    }
  }

  static float[] floats(String value) {
    String[] v = value.split(",");
    float[] floats = new float[v.length];
    for (int d = 0; d < v.length; d++) {
      floats[d] = Float.parseFloat(v[d]);
    }
    return floats;
  }

  /** What a {@code .si} file says, but for its id and what the JVM and the clock put in it. */
  static String segmentInfo(SegmentInfo info) {
    Map<String, String> diagnostics = new TreeMap<>(info.getDiagnostics());
    diagnostics.keySet().retainAll(List.of("source", "mergeFactor", "mergeMaxNumSegments"));
    return "version="
        + info.getVersion()
        + " min="
        + info.getMinVersion()
        + " maxDoc="
        + info.maxDoc()
        + " cfs="
        + info.getUseCompoundFile()
        + " blocks="
        + info.getHasBlocks()
        + " sort="
        + info.getIndexSort()
        + " attributes="
        + new TreeMap<>(info.getAttributes())
        + " diagnostics="
        + diagnostics
        + " files="
        + new TreeSet<>(info.files());
  }

  @SuppressWarnings("unchecked")
  static Map<Integer, long[]> overlays(SegmentCommitInfo info) {
    try {
      return new TreeMap<>(
          (Map<Integer, long[]>)
              SegmentCommitInfo.class.getMethod("getDocValuesOverlays").invoke(info));
    } catch (NoSuchMethodException e) {
      return Map.of();
    } catch (ReflectiveOperationException e) {
      throw new AssertionError(e);
    }
  }

  static void state(PrintStream out, int commit, Path path) throws IOException {
    HexFormat hex = HexFormat.of();
    try (FSDirectory dir = FSDirectory.open(path)) {
      SegmentInfos infos = SegmentInfos.readLatestCommit(dir);
      out.println(
          "commit " + commit + " " + infos.getSegmentsFileName() + " " + hex.formatHex(infos.getId()));
      for (SegmentCommitInfo info : infos) {
        out.println(
            "segment "
                + commit
                + " "
                + info.info.name
                + " "
                + hex.formatHex(info.info.getId())
                + " "
                + hex.formatHex(info.getId()));
        out.println("si " + commit + " " + info.info.name + " " + segmentInfo(info.info));
        out.println(
            "gens "
                + commit
                + " "
                + info.info.name
                + " fnm="
                + info.getFieldInfosGen()
                + " dv="
                + info.getDocValuesGen()
                + " del="
                + info.getDelGen()
                + "/"
                + info.getDelCount()
                + "/"
                + info.getSoftDelCount());
        for (Map.Entry<Integer, long[]> e : overlays(info).entrySet()) {
          out.println(
              "overlay "
                  + commit
                  + " "
                  + info.info.name
                  + " "
                  + e.getKey()
                  + " "
                  + Arrays.toString(e.getValue()));
        }
      }
    }
  }

  static void dump(PrintStream out, Path index) throws IOException {
    try (Directory dir = FSDirectory.open(index)) {
      ByteArrayOutputStream log = new ByteArrayOutputStream();
      CheckIndex.Status status;
      try (CheckIndex checker = new CheckIndex(dir)) {
        checker.setLevel(CheckIndex.Level.MAX_VALUE);
        checker.setInfoStream(new PrintStream(log, true, StandardCharsets.UTF_8), true);
        status = checker.checkIndex();
      }
      if (status.clean == false) {
        System.err.print(log.toString(StandardCharsets.UTF_8));
      }
      out.println("clean=" + status.clean);
      try (DirectoryReader reader = DirectoryReader.open(dir)) {
        out.println("docs=" + reader.numDocs() + "/" + reader.maxDoc());
        for (LeafReaderContext context : reader.leaves()) {
          dumpLeaf(out, context.ord, context.reader());
        }
        dumpSearches(out, reader);
      }
    }
  }

  /** {@code text} on one line, without spaces. */
  static String text(String text) {
    StringBuilder b = new StringBuilder();
    for (int i = 0; i < text.length(); i++) {
      char c = text.charAt(i);
      if (c == ' ') {
        b.append('_');
      } else if (c > 0x20 && c < 0x7f) {
        b.append(c);
      } else {
        b.append(String.format("\\u%04x", (int) c));
      }
    }
    return b.toString();
  }

  static String hex(BytesRef bytes) {
    return HexFormat.of().formatHex(bytes.bytes, bytes.offset, bytes.offset + bytes.length);
  }

  static String stored(IndexableField f) {
    Number number = f.numericValue();
    if (number instanceof Float x) {
      return String.format("Float:%08x", Float.floatToRawIntBits(x));
    } else if (number instanceof Double x) {
      return String.format("Double:%016x", Double.doubleToRawLongBits(x));
    } else if (number != null) {
      return number.getClass().getSimpleName() + ":" + number;
    } else if (f.binaryValue() != null) {
      return "bytes:" + hex(f.binaryValue());
    }
    return text(f.stringValue());
  }

  /** The nearest documents to the first vector of each vector field, with their scores. */
  static void dumpSearches(PrintStream out, DirectoryReader reader) throws IOException {
    IndexSearcher searcher = new IndexSearcher(reader);
    TreeSet<String> done = new TreeSet<>();
    for (LeafReaderContext context : reader.leaves()) {
      for (FieldInfo info : context.reader().getFieldInfos()) {
        if (info.hasVectorValues() == false || done.contains(info.name)) {
          continue;
        }
        Query query;
        if (info.getVectorEncoding() == VectorEncoding.FLOAT32) {
          FloatVectorValues values = context.reader().getFloatVectorValues(info.name);
          if (values == null || values.size() == 0) {
            continue;
          }
          query = new KnnFloatVectorQuery(info.name, values.vectorValue(0).clone(), 10);
        } else {
          ByteVectorValues values = context.reader().getByteVectorValues(info.name);
          if (values == null || values.size() == 0) {
            continue;
          }
          query = new KnnByteVectorQuery(info.name, values.vectorValue(0).clone(), 10);
        }
        done.add(info.name);
        StringBuilder b = new StringBuilder("knn " + info.name);
        for (ScoreDoc hit : searcher.search(query, 10).scoreDocs) {
          b.append(String.format(" %d/%08x", hit.doc, Float.floatToRawIntBits(hit.score)));
        }
        out.println(b);
      }
    }
  }

  static void dumpPoints(PrintStream out, int ord, LeafReader leaf, FieldInfo info)
      throws IOException {
    PointValues points = leaf.getPointValues(info.name);
    if (points == null) {
      return;
    }
    StringBuilder b = new StringBuilder("points " + ord + " " + info.name);
    b.append(' ').append(points.size()).append('/').append(points.getDocCount());
    b.append(" dims=").append(points.getNumDimensions());
    b.append('/').append(points.getNumIndexDimensions());
    b.append('/').append(points.getBytesPerDimension());
    b.append(" min=").append(HexFormat.of().formatHex(points.getMinPackedValue()));
    b.append(" max=").append(HexFormat.of().formatHex(points.getMaxPackedValue()));
    points.intersect(
        new PointValues.IntersectVisitor() {
          @Override
          public void visit(int docID) {
            throw new AssertionError();
          }

          @Override
          public void visit(int docID, byte[] packedValue) {
            b.append(' ').append(docID).append('=').append(HexFormat.of().formatHex(packedValue));
          }

          @Override
          public PointValues.Relation compare(byte[] minPackedValue, byte[] maxPackedValue) {
            return PointValues.Relation.CELL_CROSSES_QUERY;
          }
        });
    out.println(b);
  }

  static void dumpVectors(PrintStream out, int ord, LeafReader leaf, FieldInfo info)
      throws IOException {
    if (info.hasVectorValues() == false) {
      return;
    }
    StringBuilder b = new StringBuilder("vectors " + ord + " " + info.name);
    b.append(' ').append(info.getVectorEncoding()).append(' ');
    b.append(info.getVectorSimilarityFunction());
    if (info.getVectorEncoding() == VectorEncoding.FLOAT32) {
      FloatVectorValues values = leaf.getFloatVectorValues(info.name);
      b.append(' ').append(values.size()).append('/').append(values.dimension());
      KnnVectorValues.DocIndexIterator it = values.iterator();
      while (it.nextDoc() != DocIdSetIterator.NO_MORE_DOCS) {
        b.append(' ').append(it.docID()).append('=');
        for (float v : values.vectorValue(it.index())) {
          b.append(String.format("%08x", Float.floatToRawIntBits(v)));
        }
      }
    } else {
      ByteVectorValues values = leaf.getByteVectorValues(info.name);
      b.append(' ').append(values.size()).append('/').append(values.dimension());
      KnnVectorValues.DocIndexIterator it = values.iterator();
      while (it.nextDoc() != DocIdSetIterator.NO_MORE_DOCS) {
        b.append(' ').append(it.docID()).append('=');
        b.append(HexFormat.of().formatHex(values.vectorValue(it.index())));
      }
    }
    out.println(b);
  }

  static void dumpSkipper(PrintStream out, int ord, LeafReader leaf, FieldInfo info)
      throws IOException {
    DocValuesSkipper skipper = leaf.getDocValuesSkipper(info.name);
    if (skipper == null) {
      return;
    }
    StringBuilder b = new StringBuilder("skipper " + ord + " " + info.name);
    b.append(' ').append(skipper.minValue()).append("..").append(skipper.maxValue());
    b.append('/').append(skipper.docCount());
    skipper.advance(0);
    while (skipper.minDocID(0) != DocIdSetIterator.NO_MORE_DOCS) {
      for (int level = 0; level < skipper.numLevels(); level++) {
        b.append(level == 0 ? " " : "|");
        b.append(skipper.minDocID(level)).append('-').append(skipper.maxDocID(level));
        b.append('=').append(skipper.minValue(level)).append("..").append(skipper.maxValue(level));
        b.append('/').append(skipper.docCount(level));
      }
      skipper.advance(skipper.maxDocID(0) + 1);
    }
    out.println(b);
  }

  static String position(PostingsEnum pe) throws IOException {
    StringBuilder b = new StringBuilder();
    b.append(':').append(pe.nextPosition());
    b.append(',').append(pe.startOffset()).append(',').append(pe.endOffset());
    if (pe.getPayload() != null) {
      b.append(',').append(hex(pe.getPayload()));
    }
    return b.toString();
  }

  static void dumpLeaf(PrintStream out, int ord, LeafReader leaf) throws IOException {
    out.println("sort " + ord + " " + leaf.getMetaData().sort());
    Bits live = leaf.getLiveDocs();
    for (int doc = 0; doc < leaf.maxDoc(); doc++) {
      StringBuilder b = new StringBuilder("doc " + ord + " " + doc);
      b.append(live == null || live.get(doc) ? " live" : " deleted");
      for (IndexableField f : leaf.storedFields().document(doc)) {
        b.append(' ').append(text(f.name())).append('=').append(stored(f));
      }
      Fields vectors = leaf.termVectors().get(doc);
      if (vectors != null) {
        for (String name : vectors) {
          b.append(" tv:").append(text(name));
          TermsEnum te = vectors.terms(name).iterator();
          while (te.next() != null) {
            b.append(',').append(text(te.term().utf8ToString())).append('/');
            b.append(te.totalTermFreq());
            PostingsEnum pe = te.postings(null, PostingsEnum.ALL);
            pe.nextDoc();
            Terms terms = vectors.terms(name);
            for (int i = 0; (terms.hasPositions() || terms.hasOffsets()) && i < pe.freq(); i++) {
              b.append(position(pe));
            }
          }
        }
      }
      out.println(b);
    }
    for (FieldInfo info : leaf.getFieldInfos()) {
      Terms terms = leaf.terms(info.name);
      if (terms != null) {
        TermsEnum te = terms.iterator();
        while (te.next() != null) {
          StringBuilder b = new StringBuilder("term " + ord + " " + text(info.name) + " ");
          b.append(text(te.term().utf8ToString()));
          PostingsEnum pe = te.postings(null, PostingsEnum.ALL);
          for (int doc = pe.nextDoc(); doc != DocIdSetIterator.NO_MORE_DOCS; doc = pe.nextDoc()) {
            b.append(' ').append(doc).append('/').append(pe.freq());
            for (int i = 0; terms.hasPositions() && i < pe.freq(); i++) {
              b.append(position(pe));
            }
          }
          out.println(b);
        }
      }
      NumericDocValues norms = leaf.getNormValues(info.name);
      if (norms != null) {
        StringBuilder b = new StringBuilder("norm " + ord + " " + text(info.name));
        while (norms.nextDoc() != DocIdSetIterator.NO_MORE_DOCS) {
          b.append(' ').append(norms.docID()).append('=').append(norms.longValue());
        }
        out.println(b);
      }
      dumpPoints(out, ord, leaf, info);
      dumpVectors(out, ord, leaf, info);
      dumpSkipper(out, ord, leaf, info);
      List<String> next = new ArrayList<>();
      List<String> exact = new ArrayList<>();
      List<String> skips = new ArrayList<>();
      dumpValues(leaf, info, next, exact, skips);
      if (info.getDocValuesType() != org.apache.lucene.index.DocValuesType.NONE) {
        String head = " " + ord + " " + info.name + " gen=" + info.getDocValuesGen() + " ";
        out.println("next" + head + String.join(" ", next));
        out.println("exact" + head + String.join(" ", exact));
        out.println("skip" + head + String.join(" ", skips));
      }
    }
  }

  interface Values {
    DocIdSetIterator iterator() throws IOException;

    boolean exact(DocIdSetIterator it, int doc) throws IOException;

    String value(DocIdSetIterator it) throws IOException;
  }

  static void dumpValues(
      LeafReader leaf, FieldInfo info, List<String> next, List<String> exact, List<String> skips)
      throws IOException {
    String name = info.name;
    Values values =
        switch (info.getDocValuesType()) {
          case NONE -> null;
          case NUMERIC ->
              new Values() {
                @Override
                public DocIdSetIterator iterator() throws IOException {
                  return leaf.getNumericDocValues(name);
                }

                @Override
                public boolean exact(DocIdSetIterator it, int doc) throws IOException {
                  return ((NumericDocValues) it).advanceExact(doc);
                }

                @Override
                public String value(DocIdSetIterator it) throws IOException {
                  return Long.toString(((NumericDocValues) it).longValue());
                }
              };
          case BINARY ->
              new Values() {
                @Override
                public DocIdSetIterator iterator() throws IOException {
                  return leaf.getBinaryDocValues(name);
                }

                @Override
                public boolean exact(DocIdSetIterator it, int doc) throws IOException {
                  return ((BinaryDocValues) it).advanceExact(doc);
                }

                @Override
                public String value(DocIdSetIterator it) throws IOException {
                  return text(((BinaryDocValues) it).binaryValue().utf8ToString());
                }
              };
          case SORTED_NUMERIC ->
              new Values() {
                @Override
                public DocIdSetIterator iterator() throws IOException {
                  return leaf.getSortedNumericDocValues(name);
                }

                @Override
                public boolean exact(DocIdSetIterator it, int doc) throws IOException {
                  return ((SortedNumericDocValues) it).advanceExact(doc);
                }

                @Override
                public String value(DocIdSetIterator it) throws IOException {
                  SortedNumericDocValues dv = (SortedNumericDocValues) it;
                  int count = dv.docValueCount();
                  StringBuilder b = new StringBuilder();
                  for (int i = 0; i < count; i++) {
                    b.append(i == 0 ? "" : ",").append(dv.nextValue());
                  }
                  return b.toString();
                }
              };
          case SORTED ->
              new Values() {
                @Override
                public DocIdSetIterator iterator() throws IOException {
                  return leaf.getSortedDocValues(name);
                }

                @Override
                public boolean exact(DocIdSetIterator it, int doc) throws IOException {
                  return ((SortedDocValues) it).advanceExact(doc);
                }

                @Override
                public String value(DocIdSetIterator it) throws IOException {
                  SortedDocValues dv = (SortedDocValues) it;
                  return text(dv.lookupOrd(dv.ordValue()).utf8ToString());
                }
              };
          case SORTED_SET ->
              new Values() {
                @Override
                public DocIdSetIterator iterator() throws IOException {
                  return leaf.getSortedSetDocValues(name);
                }

                @Override
                public boolean exact(DocIdSetIterator it, int doc) throws IOException {
                  return ((SortedSetDocValues) it).advanceExact(doc);
                }

                @Override
                public String value(DocIdSetIterator it) throws IOException {
                  SortedSetDocValues dv = (SortedSetDocValues) it;
                  int count = dv.docValueCount();
                  StringBuilder b = new StringBuilder();
                  for (int i = 0; i < count; i++) {
                    b.append(i == 0 ? "" : ",").append(text(dv.lookupOrd(dv.nextOrd()).utf8ToString()));
                  }
                  return b.toString();
                }
              };
        };
    if (values == null) {
      return;
    }
    DocIdSetIterator it = values.iterator();
    if (it == null) {
      next.add("null");
      return;
    }
    for (int doc = it.nextDoc(); doc != DocIdSetIterator.NO_MORE_DOCS; doc = it.nextDoc()) {
      next.add(doc + "=" + values.value(it));
    }
    it = values.iterator();
    for (int doc = 0; doc < leaf.maxDoc(); doc += 1 + doc % 3) {
      exact.add(doc + "=" + (values.exact(it, doc) ? values.value(it) : "-"));
    }
    it = values.iterator();
    for (int doc = it.advance(1 % leaf.maxDoc());
        doc != DocIdSetIterator.NO_MORE_DOCS;
        doc = doc + 5 >= leaf.maxDoc() ? DocIdSetIterator.NO_MORE_DOCS : it.advance(doc + 5)) {
      skips.add(doc + "=" + values.value(it));
    }
  }
}
