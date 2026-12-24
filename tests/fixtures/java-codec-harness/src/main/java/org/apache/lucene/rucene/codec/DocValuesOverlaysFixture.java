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
import org.apache.lucene.document.BinaryDocValuesField;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.FieldType;
import org.apache.lucene.document.NumericDocValuesField;
import org.apache.lucene.document.SortedDocValuesField;
import org.apache.lucene.document.SortedNumericDocValuesField;
import org.apache.lucene.document.SortedSetDocValuesField;
import org.apache.lucene.document.StringField;
import org.apache.lucene.index.BinaryDocValues;
import org.apache.lucene.index.CheckIndex;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.FieldInfo;
import org.apache.lucene.index.FieldInvertState;
import org.apache.lucene.index.Fields;
import org.apache.lucene.index.IndexOptions;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.IndexableField;
import org.apache.lucene.index.LeafReader;
import org.apache.lucene.index.LeafReaderContext;
import org.apache.lucene.index.LogDocMergePolicy;
import org.apache.lucene.index.NoMergePolicy;
import org.apache.lucene.index.NumericDocValues;
import org.apache.lucene.index.PostingsEnum;
import org.apache.lucene.index.SegmentCommitInfo;
import org.apache.lucene.index.SegmentInfos;
import org.apache.lucene.index.SerialMergeScheduler;
import org.apache.lucene.index.SortedDocValues;
import org.apache.lucene.index.SortedNumericDocValues;
import org.apache.lucene.index.SortedSetDocValues;
import org.apache.lucene.index.Term;
import org.apache.lucene.index.Terms;
import org.apache.lucene.index.TermsEnum;
import org.apache.lucene.search.DocIdSetIterator;
import org.apache.lucene.search.similarities.BM25Similarity;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FSDirectory;
import org.apache.lucene.util.Bits;
import org.apache.lucene.util.BytesRef;

/**
 * Oracle for incremental doc-values updates, their files and the {@code segments_N} that lists
 * them.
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
 *   doc ID GROUP FIELD:TYPE:VALUE...       TYPE: N numeric, B binary, S sorted-numeric (1,2,3),
 *                                          O sorted, T sorted-set (a,b), X text (words joined by _)
 *   un|us FIELD:TEXT DVFIELD LONG          update a numeric / sorted-numeric value
 *   ub FIELD:TEXT DVFIELD TEXT             update a binary value
 *   rn|rb|rs FIELD:TEXT DVFIELD            remove a value (updateDocValues without a value)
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

  static {
    TEXT.setIndexOptions(IndexOptions.DOCS_AND_FREQS_AND_POSITIONS);
    TEXT.setTokenized(true);
    TEXT.setStored(true);
    TEXT.setStoreTermVectors(true);
    TEXT.setStoreTermVectorPositions(true);
    TEXT.freeze();
  }

  static void write(PrintStream out, Path index, Path opsFile, Path snapshots) throws Exception {
    List<String> ops = Files.readAllLines(opsFile);
    IndexWriterConfig config = new IndexWriterConfig();
    config.setUseCompoundFile(false);
    config.setMergePolicy(NoMergePolicy.INSTANCE);
    config.setMergeScheduler(new SerialMergeScheduler());
    int at = 0;
    for (; at < ops.size(); at++) {
      String[] op = ops.get(at).split(" ");
      if (op[0].equals("overlays")) {
        IndexWriterConfig.class
            .getMethod("setMaxDocValuesOverlays", int.class)
            .invoke(config, Integer.parseInt(op[1]));
      } else if (op[0].equals("merges")) {
        LogDocMergePolicy policy = new LogDocMergePolicy();
        policy.setNoCFSRatio(0);
        config.setMergePolicy(policy);
      } else if (op[0].equals("badsim")) {
        config.setSimilarity(new BadSimilarity(op[1]));
      } else {
        break;
      }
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
      case "un" -> writer.updateNumericDocValue(term(op[1]), op[2], Long.parseLong(op[3]));
      case "ub" -> writer.updateBinaryDocValue(term(op[1]), op[2], new BytesRef(op[3]));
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
        default -> throw new AssertionError(parts[1]);
      }
    }
    return doc;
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
                + info.getDelCount());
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
      }
    }
  }

  static void dumpLeaf(PrintStream out, int ord, LeafReader leaf) throws IOException {
    Bits live = leaf.getLiveDocs();
    for (int doc = 0; doc < leaf.maxDoc(); doc++) {
      StringBuilder b = new StringBuilder("doc " + ord + " " + doc);
      b.append(live == null || live.get(doc) ? " live" : " deleted");
      for (IndexableField f : leaf.storedFields().document(doc)) {
        b.append(' ').append(f.name()).append('=').append(f.stringValue().replace(' ', '_'));
      }
      Fields vectors = leaf.termVectors().get(doc);
      if (vectors != null) {
        for (String name : vectors) {
          b.append(" tv:").append(name);
          TermsEnum te = vectors.terms(name).iterator();
          while (te.next() != null) {
            b.append(',').append(te.term().utf8ToString()).append('/').append(te.totalTermFreq());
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
          StringBuilder b = new StringBuilder("term " + ord + " " + info.name + " ");
          b.append(te.term().utf8ToString());
          PostingsEnum pe = te.postings(null, PostingsEnum.FREQS);
          for (int doc = pe.nextDoc(); doc != DocIdSetIterator.NO_MORE_DOCS; doc = pe.nextDoc()) {
            b.append(' ').append(doc).append('/').append(pe.freq());
          }
          out.println(b);
        }
      }
      NumericDocValues norms = leaf.getNormValues(info.name);
      if (norms != null) {
        StringBuilder b = new StringBuilder("norm " + ord + " " + info.name);
        while (norms.nextDoc() != DocIdSetIterator.NO_MORE_DOCS) {
          b.append(' ').append(norms.docID()).append('=').append(norms.longValue());
        }
        out.println(b);
      }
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
                  return ((BinaryDocValues) it).binaryValue().utf8ToString();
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
                  return dv.lookupOrd(dv.ordValue()).utf8ToString();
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
                    b.append(i == 0 ? "" : ",").append(dv.lookupOrd(dv.nextOrd()).utf8ToString());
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
