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
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HexFormat;
import java.util.List;
import java.util.Set;
import java.util.TreeSet;
import java.util.stream.Stream;
import org.apache.lucene.codecs.CodecUtil;
import org.apache.lucene.codecs.KnnVectorsFormat;
import org.apache.lucene.codecs.lucene104.Lucene104Codec;
import org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsFormat;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.DoubleDocValuesField;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.FloatDocValuesField;
import org.apache.lucene.document.KnnFloatVectorField;
import org.apache.lucene.document.LatLonDocValuesField;
import org.apache.lucene.document.SortedNumericDocValuesField;
import org.apache.lucene.document.StoredField;
import org.apache.lucene.document.StringField;
import org.apache.lucene.document.XYDocValuesField;
import org.apache.lucene.index.CheckIndex;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.FilteredTermsEnum;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.LeafReader;
import org.apache.lucene.index.LeafReaderContext;
import org.apache.lucene.index.Term;
import org.apache.lucene.index.Terms;
import org.apache.lucene.index.TermsEnum;
import org.apache.lucene.index.VectorSimilarityFunction;
import org.apache.lucene.search.BayesianScoreQuery;
import org.apache.lucene.search.BooleanClause;
import org.apache.lucene.search.BooleanQuery;
import org.apache.lucene.search.BoostAttribute;
import org.apache.lucene.search.BulkScorer;
import org.apache.lucene.search.CombinedFieldQuery;
import org.apache.lucene.search.ConstantScoreScorer;
import org.apache.lucene.search.ConstantScoreWeight;
import org.apache.lucene.search.DisjunctionMaxQuery;
import org.apache.lucene.search.CollectionStatistics;
import org.apache.lucene.search.DocIdSetIterator;
import org.apache.lucene.search.Explanation;
import org.apache.lucene.search.FieldDoc;
import org.apache.lucene.search.FilterScorer;
import org.apache.lucene.search.IndexSearcher;
import org.apache.lucene.search.LeafCollector;
import org.apache.lucene.search.MatchAllDocsQuery;
import org.apache.lucene.search.MultiTermQuery;
import org.apache.lucene.search.Query;
import org.apache.lucene.search.QueryVisitor;
import org.apache.lucene.search.Scorable;
import org.apache.lucene.search.ScoreDoc;
import org.apache.lucene.search.ScoreMode;
import org.apache.lucene.search.Scorer;
import org.apache.lucene.search.ScorerSupplier;
import org.apache.lucene.search.Sort;
import org.apache.lucene.search.SortField;
import org.apache.lucene.search.SortedNumericSelector;
import org.apache.lucene.search.SortedNumericSortField;
import org.apache.lucene.search.TermStatistics;
import org.apache.lucene.search.TopDocs;
import org.apache.lucene.search.TwoPhaseIterator;
import org.apache.lucene.search.Weight;
import org.apache.lucene.search.similarities.Similarity;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FSDirectory;
import org.apache.lucene.store.IOContext;
import org.apache.lucene.store.IndexInput;
import org.apache.lucene.util.AttributeSource;
import org.apache.lucene.util.BytesRef;
import org.apache.lucene.util.NumericUtils;
import org.apache.lucene.util.mutable.MutableValueDouble;
import org.apache.lucene.util.mutable.MutableValueFloat;
import org.apache.lucene.util.quantization.OptimizedScalarQuantizer;

/**
 * Where Lucene reads {@code float} and {@code double} values through {@code Float.compare}, {@code
 * Float.floatToIntBits} and their {@code double} counterparts. The Rust side is {@code
 * tests/java_float_order.rs}, which prints the same lines.
 *
 * <p>Usage: {@code FloatOrderOracle mutable | index | check <folder> | distances | rewrites |
 * zero-boosts | clauses | minimum-scores | equality | vectors | operands}. The mode {@code check} prints the verdict of {@code CheckIndex} on
 * each index in a sub-folder, in the order of their names.
 */
public class FloatOrderOracle {

  private static final PrintStream OUT = new PrintStream(System.out, true, StandardCharsets.UTF_8);

  /** Zeros, numbers, infinities, and quiet NaNs with either sign and a payload. */
  private static final int[] FLOATS = {
    0x00000000, 0x80000000, 0x3f800000, 0xbf800000, 0x40000000, 0xc0000000, 0x7f800000, 0xff800000,
    0x7fc00000, 0xffc00000, 0x7fc00001, 0xffc12345
  };

  private static final long[] DOUBLES = {
    0x0000000000000000L,
    0x8000000000000000L,
    0x3ff0000000000000L,
    0xbff0000000000000L,
    0x4000000000000000L,
    0xc000000000000000L,
    0x7ff0000000000000L,
    0xfff0000000000000L,
    0x7ff8000000000000L,
    0xfff8000000000000L,
    0x7ff8000000000001L,
    0xfff8000012345678L
  };

  public static void main(String[] args) throws Exception {
    switch (args[0]) {
      case "mutable" -> mutable();
      case "index" -> index();
      case "check" -> check(Path.of(args[1]));
      case "distances" -> distances();
      case "rewrites" -> rewrites();
      case "zero-boosts" -> zeroBoosts();
      case "clauses" -> clauses();
      case "minimum-scores" -> minimumScores();
      case "equality" -> equality();
      case "vectors" -> vectors();
      case "operands" -> operands();
      default -> throw new IllegalArgumentException(args[0]);
    }
  }

  private static void mutable() {
    for (int a : FLOATS) {
      MutableValueFloat left = new MutableValueFloat();
      left.value = Float.intBitsToFloat(a);
      OUT.printf("float %08x hash %d%n", a, left.hashCode());
      for (int b : FLOATS) {
        MutableValueFloat right = new MutableValueFloat();
        right.value = Float.intBitsToFloat(b);
        OUT.printf("float %08x %08x %d%n", a, b, left.compareSameType(right));
      }
    }
    for (long a : DOUBLES) {
      MutableValueDouble left = new MutableValueDouble();
      left.value = Double.longBitsToDouble(a);
      OUT.printf("double %016x hash %d%n", a, left.hashCode());
      for (long b : DOUBLES) {
        MutableValueDouble right = new MutableValueDouble();
        right.value = Double.longBitsToDouble(b);
        OUT.printf("double %016x %016x %d%n", a, b, left.compareSameType(right));
      }
    }
  }

  private static void index() throws Exception {
    for (String field : new String[] {"f", "d", "sf", "sd"}) {
      boolean isFloat = field.endsWith("f");
      SortField.Type type = isFloat ? SortField.Type.FLOAT : SortField.Type.DOUBLE;
      for (boolean reverse : new boolean[] {false, true}) {
        for (int missing = 0; missing < 3; missing++) {
          Object missingValue =
              switch (missing) {
                case 0 -> null;
                case 1 ->
                    isFloat
                        ? (Object) Float.intBitsToFloat(0xffc00000)
                        : (Object) Double.longBitsToDouble(0xfff8000000000000L);
                default -> isFloat ? (Object) (-1.5f) : (Object) (-1.5d);
              };
          SortField sortField =
              field.startsWith("s")
                  ? new SortedNumericSortField(
                      field, type, reverse, SortedNumericSelector.Type.MIN, missingValue)
                  : new SortField(field, type, reverse, missingValue);
          for (int segments : new int[] {1, 3}) {
            for (boolean anyNaN : new boolean[] {false, true}) {
              OUT.printf(
                  "sort %s reverse %b missing %d segments %d any NaN %b%n",
                  field, reverse, missing, segments, anyNaN);
              index(new Sort(sortField), segments, anyNaN);
            }
          }
        }
      }
    }
  }

  /** The verdicts of {@code CheckIndex} on the indexes in the sub-folders of {@code folder}. */
  private static void check(Path folder) throws IOException {
    List<Path> indexes;
    try (Stream<Path> children = Files.list(folder)) {
      indexes = children.sorted().toList();
    }
    for (Path index : indexes) {
      try (Directory dir = FSDirectory.open(index)) {
        check(dir);
      }
    }
  }

  private static void check(Directory dir) throws IOException {
    try (CheckIndex checkIndex = new CheckIndex(dir)) {
      // The default level reads the checksums only, and not the index sort.
      checkIndex.setLevel(CheckIndex.Level.MIN_LEVEL_FOR_INTEGRITY_CHECKS);
      CheckIndex.Status status = checkIndex.checkIndex();
      Throwable sort = status.segmentInfos.get(0).indexSortStatus.error;
      OUT.println(
          "check segments "
              + status.segmentInfos.size()
              + " clean "
              + status.clean
              + " sort "
              + (sort == null ? "ok" : "wrong"));
    }
  }

  /**
   * Two or three documents of every value, and one document in five without any. Unless {@code
   * anyNaN}, every NaN has the bits of {@code Float.NaN} or {@code Double.NaN}: a merge reads the
   * raw bits, so it puts a NaN with the sign bit before every number, where {@code CheckIndex}
   * expects it after them.
   */
  private static void index(Sort sort, int segments, boolean anyNaN) throws Exception {
    try (ByteBuffersDirectory dir = new ByteBuffersDirectory()) {
      try (IndexWriter writer =
          new IndexWriter(dir, new IndexWriterConfig(null).setIndexSort(sort))) {
        int docs = 30;
        for (int i = 0; i < docs; i++) {
          Document doc = new Document();
          doc.add(new StoredField("id", i));
          float f = Float.intBitsToFloat(FLOATS[i % FLOATS.length]);
          double d = Double.longBitsToDouble(DOUBLES[i % DOUBLES.length]);
          if (!anyNaN) {
            f = Float.isNaN(f) ? Float.NaN : f;
            d = Double.isNaN(d) ? Double.NaN : d;
          }
          doc.add(new StoredField("f", f));
          doc.add(new StoredField("d", d));
          if (i % 5 != 4) {
            doc.add(new FloatDocValuesField("f", f));
            doc.add(new DoubleDocValuesField("d", d));
            doc.add(new SortedNumericDocValuesField("sf", NumericUtils.floatToSortableInt(f)));
            doc.add(new SortedNumericDocValuesField("sd", NumericUtils.doubleToSortableLong(d)));
          }
          writer.addDocument(doc);
          if ((i + 1) % (docs / segments) == 0) {
            writer.commit();
          }
        }
        writer.forceMerge(1);
      }
      try (DirectoryReader reader = DirectoryReader.open(dir)) {
        LeafReader leaf = reader.leaves().get(0).reader();
        for (int doc = 0; doc < leaf.maxDoc(); doc++) {
          Document stored = leaf.storedFields().document(doc);
          OUT.printf(
              "%d %08x %016x%n",
              stored.getField("id").numericValue().intValue(),
              Float.floatToRawIntBits(stored.getField("f").numericValue().floatValue()),
              Double.doubleToRawLongBits(stored.getField("d").numericValue().doubleValue()));
        }
      }
      check(dir);
    }
  }

  /** The NaNs of the modes below: {@code Float.NaN}, and one with the sign bit set. */
  private static final int[] NANS = {0x7fc00000, 0xffc00000};

  /** An index of one segment. */
  private static DirectoryReader index(Directory dir, Iterable<Document> docs) throws IOException {
    try (IndexWriter writer = new IndexWriter(dir, new IndexWriterConfig(null))) {
      for (Document doc : docs) {
        writer.addDocument(doc);
      }
      writer.forceMerge(1);
    }
    return DirectoryReader.open(dir);
  }

  private static String hits(TopDocs top) {
    StringBuilder line = new StringBuilder();
    for (ScoreDoc hit : top.scoreDocs) {
      line.append(' ').append(hit.doc);
      for (Object value : ((FieldDoc) hit).fields) {
        line.append('=').append(value);
      }
    }
    return line.toString();
  }

  /**
   * Distance sorts from an origin that is NaN ({@code XYPointSortField} does not check it), and
   * after a hit whose distance is NaN.
   */
  private static void distances() throws IOException {
    List<Document> docs = new ArrayList<>();
    for (int i = 0; i < 6; i++) {
      Document doc = new Document();
      if (i % 3 != 1) {
        doc.add(new XYDocValuesField("xy", i, -i));
        doc.add(new LatLonDocValuesField("geo", i, -i));
      }
      docs.add(doc);
    }
    try (Directory dir = new ByteBuffersDirectory();
        DirectoryReader reader = index(dir, docs)) {
      IndexSearcher searcher = new IndexSearcher(reader);
      for (int bits : NANS) {
        float nan = Float.intBitsToFloat(bits);
        for (int n : new int[] {2, 6}) {
          Sort sort = new Sort(XYDocValuesField.newDistanceSort("xy", nan, 1));
          OUT.printf(
              "xy origin %08x top %d%s%n",
              bits, n, hits(searcher.search(MatchAllDocsQuery.INSTANCE, n, sort)));
        }
        for (SortField field :
            new SortField[] {
              XYDocValuesField.newDistanceSort("xy", 1, 1),
              LatLonDocValuesField.newDistanceSort("geo", 1, 1)
            }) {
          FieldDoc after = new FieldDoc(-1, Float.NaN, new Object[] {(double) nan});
          OUT.printf(
              "%s after %08x%s%n",
              field.getField(),
              bits,
              hits(
                  searcher.searchAfter(
                      after, MatchAllDocsQuery.INSTANCE, 6, new Sort(field))));
        }
      }
    }
  }

  /** A {@code MultiTermQuery} on the terms {@code a} to {@code d} with one boost for each. */
  private static final class BoostedTerms extends MultiTermQuery {
    private final float[] boosts;

    BoostedTerms(float[] boosts, RewriteMethod method) {
      super("f", method);
      this.boosts = boosts;
    }

    @Override
    protected TermsEnum getTermsEnum(Terms terms, AttributeSource atts) throws IOException {
      return new FilteredTermsEnum(terms.iterator(), false) {
        private final BoostAttribute boost = attributes().addAttribute(BoostAttribute.class);

        @Override
        protected AcceptStatus accept(BytesRef term) {
          boost.setBoost(boosts[term.bytes[term.offset] - 'a']);
          return AcceptStatus.YES;
        }
      };
    }

    @Override
    public String toString(String field) {
      return "BoostedTerms";
    }

    @Override
    public void visit(QueryVisitor visitor) {}
  }

  /** The terms {@code TopTermsRewrite} keeps: those with the highest boosts, NaN being the highest. */
  private static void rewrites() throws IOException {
    List<Document> docs = new ArrayList<>();
    for (String term : new String[] {"a", "b", "c", "d"}) {
      Document doc = new Document();
      doc.add(new StringField("f", term, Field.Store.NO));
      docs.add(doc);
    }
    try (Directory dir = new ByteBuffersDirectory();
        DirectoryReader reader = index(dir, docs)) {
      IndexSearcher searcher = new IndexSearcher(reader);
      for (int bits : NANS) {
        for (int at = 0; at < 4; at++) {
          float[] boosts = {1, 3, 2, 4};
          boosts[at] = Float.intBitsToFloat(bits);
          for (MultiTermQuery.RewriteMethod method :
              new MultiTermQuery.RewriteMethod[] {
                new MultiTermQuery.TopTermsBlendedFreqScoringRewrite(2),
                new MultiTermQuery.TopTermsScoringBooleanQueryRewrite(2)
              }) {
            String result;
            try {
              Query query = new BoostedTerms(boosts, method);
              Set<Term> terms = new TreeSet<>();
              method
                  .rewrite(searcher, (MultiTermQuery) query)
                  .visit(QueryVisitor.termCollector(terms));
              result = terms.toString();
            } catch (IllegalArgumentException e) {
              result = e.toString();
            }
            OUT.printf("%08x at %d %s%n", bits, at, result);
          }
        }
      }
    }
  }

  /** The queries {@code TopTermsRewrite} builds from boosts that are zeros of either sign. */
  private static void zeroBoosts() throws IOException {
    List<Document> docs = new ArrayList<>();
    for (String term : new String[] {"a", "b", "c", "d"}) {
      Document doc = new Document();
      doc.add(new StringField("f", term, Field.Store.NO));
      docs.add(doc);
    }
    try (Directory dir = new ByteBuffersDirectory();
        DirectoryReader reader = index(dir, docs)) {
      IndexSearcher searcher = new IndexSearcher(reader);
      for (MultiTermQuery.RewriteMethod method :
          new MultiTermQuery.RewriteMethod[] {
            new MultiTermQuery.TopTermsBlendedFreqScoringRewrite(4),
            new MultiTermQuery.TopTermsScoringBooleanQueryRewrite(4)
          }) {
        Query query = new BoostedTerms(new float[] {1, -0f, 0, -2}, method);
        OUT.println(method.rewrite(searcher, (MultiTermQuery) query));
      }
    }
  }

  /**
   * A constant-score query of the documents in a range, which logs the calls of its two-phase
   * iterator, or, without a match cost, of its scorer.
   */
  private static final class Clause extends Query {
    private final char name;
    private final int max;
    private final Float matchCost;
    private final float maxScore;
    private final List<String> log;

    Clause(char name, int max, Float matchCost, float maxScore, List<String> log) {
      this.name = name;
      this.max = max;
      this.matchCost = matchCost;
      this.maxScore = maxScore;
      this.log = log;
    }

    @Override
    public Weight createWeight(IndexSearcher searcher, ScoreMode scoreMode, float boost) {
      return new ConstantScoreWeight(this, boost) {
        @Override
        public ScorerSupplier scorerSupplier(LeafReaderContext context) throws IOException {
          return new DefaultScorerSupplier(clause(scoreMode, score()));
        }

        @Override
        public boolean isCacheable(LeafReaderContext context) {
          return false;
        }
      };
    }

    private Scorer clause(ScoreMode scoreMode, float score) {
      DocIdSetIterator docs = DocIdSetIterator.range(0, max);
      if (matchCost != null) {
        return new ConstantScoreScorer(
            score,
            scoreMode,
            new TwoPhaseIterator(docs) {
              @Override
              public boolean matches() {
                log.add(name + " " + approximation.docID());
                return true;
              }

              @Override
              public float matchCost() {
                return matchCost;
              }
            });
      }
      return new FilterScorer(new ConstantScoreScorer(score, scoreMode, docs)) {
        @Override
        public float score() throws IOException {
          log.add(name + " " + docID());
          return super.score();
        }

        @Override
        public int advanceShallow(int target) throws IOException {
          log.add("shallow " + name + " " + target);
          return super.advanceShallow(target);
        }

        @Override
        public float getMaxScore(int upTo) {
          return maxScore;
        }

        @Override
        public void setMinCompetitiveScore(float minScore) {
          log.add("minimum " + name + " " + minScore);
        }
      };
    }

    @Override
    public String toString(String field) {
      return String.valueOf(name);
    }

    @Override
    public void visit(QueryVisitor visitor) {}

    @Override
    public boolean equals(Object other) {
      return other instanceof Clause clause && name == clause.name;
    }

    @Override
    public int hashCode() {
      return name;
    }
  }

  /** The four clauses {@code a} to {@code d}, two of them with {@code nan} for {@code value}. */
  private static List<Query> clauses(int max, boolean twoPhase, float nan, List<String> log) {
    List<Query> clauses = new ArrayList<>();
    float[] values = {nan, 2, nan, 1};
    for (int i = 0; i < values.length; i++) {
      clauses.add(
          twoPhase
              ? new Clause("abcd".charAt(i), max, values[i], 1, log)
              : new Clause("abcd".charAt(i), max, null, values[i], log));
    }
    return clauses;
  }

  private static Query bool(List<Query> clauses, BooleanClause.Occur occur) {
    BooleanQuery.Builder builder = new BooleanQuery.Builder();
    for (Query clause : clauses) {
      builder.add(clause, occur);
    }
    return builder.build();
  }

  /** The order in which conjunctions and disjunctions call their clauses, on 4100 documents. */
  private static void clauses() throws IOException {
    try (Directory dir = new ByteBuffersDirectory();
        DirectoryReader reader = index(dir, Collections.nCopies(4100, new Document()))) {
      IndexSearcher searcher = new IndexSearcher(reader);
      searcher.setQueryCache(null);
      LeafReaderContext leaf = reader.leaves().get(0);
      for (int bits : NANS) {
        float nan = Float.intBitsToFloat(bits);
        for (String mode : new String[] {"sparse", "dense", "must", "should", "max"}) {
          List<String> log = new ArrayList<>();
          ScoreMode scoreMode =
              mode.equals("sparse") || mode.equals("dense")
                  ? ScoreMode.COMPLETE_NO_SCORES
                  : ScoreMode.TOP_SCORES;
          Query query =
              switch (mode) {
                case "sparse" -> bool(clauses(4, true, nan, log), BooleanClause.Occur.FILTER);
                case "dense" -> bool(clauses(200, true, nan, log), BooleanClause.Occur.FILTER);
                case "must" -> bool(clauses(4, true, nan, log), BooleanClause.Occur.MUST);
                case "should" -> bool(clauses(4, false, nan, log), BooleanClause.Occur.SHOULD);
                default -> new DisjunctionMaxQuery(clauses(4, false, nan, log), 0);
              };
          Weight weight = searcher.createWeight(query, scoreMode, 1);
          if (mode.equals("max")) {
            weight.scorer(leaf).advanceShallow(0);
          } else {
            weight.bulkScorer(leaf).score(new LogCollector(log), null, 0, 4);
          }
          OUT.printf("%08x %s: %s%n", bits, mode, String.join(", ", log));
        }
      }
    }
  }

  /** The minimum scores that disjunctions and {@code BayesianScoreQuery} compute. */
  private static void minimumScores() throws IOException {
    try (Directory dir = new ByteBuffersDirectory();
        DirectoryReader reader = index(dir, Collections.nCopies(4100, new Document()))) {
      IndexSearcher searcher = new IndexSearcher(reader);
      searcher.setQueryCache(null);
      LeafReaderContext leaf = reader.leaves().get(0);
      for (int bits : NANS) {
        float nan = Float.intBitsToFloat(bits);
        for (float third : new float[] {nan, 3}) {
          // Only the first clause matches in the second window of 4096 documents, and its maximum
          // score is less than the minimum score from the first document on.
          List<String> log = new ArrayList<>();
          List<Query> clauses =
              List.of(
                  new Clause('a', 4100, null, 1, log),
                  new Clause('b', 3, null, 2, log),
                  new Clause('c', 3, null, third, log));
          Weight weight =
              searcher.createWeight(
                  bool(clauses, BooleanClause.Occur.SHOULD), ScoreMode.TOP_SCORES, 1);
          weight
              .bulkScorer(leaf)
              .score(
                  new LeafCollector() {
                    private Scorable scorer;

                    @Override
                    public void setScorer(Scorable scorer) {
                      this.scorer = scorer;
                    }

                    @Override
                    public void collect(int doc) throws IOException {
                      log.add("collect " + doc);
                      scorer.setMinCompetitiveScore(1.5f);
                    }
                  },
                  null,
                  0,
                  4100);
          OUT.printf(
              "%08x %s: %s%n",
              bits, third, String.join(", ", log.subList(log.size() - 12, log.size())));
        }
      }
      for (float beta : new float[] {-0f, 0, 1}) {
        for (float alpha : new float[] {Float.MAX_VALUE, 1}) {
          List<String> log = new ArrayList<>();
          Query query = new BayesianScoreQuery(new Clause('a', 9, null, 1, log), alpha, beta);
          Scorer scorer =
              searcher.createWeight(query, ScoreMode.TOP_SCORES, 1).scorerSupplier(leaf).get(1);
          // The largest alpha turns the inner minimum score of this value into -0.0.
          float low = alpha == 1 ? 0.25f : 0.49999997f;
          for (float minScore : new float[] {low, 0.75f, 0, 1, Float.NaN}) {
            scorer.setMinCompetitiveScore(minScore);
          }
          OUT.println("bayesian " + alpha + " " + beta + ": " + String.join(", ", log));
        }
      }
    }
  }

  private record LogCollector(List<String> log) implements LeafCollector {
    @Override
    public void setScorer(Scorable scorer) {}

    @Override
    public void collect(int doc) {
      log.add("collect " + doc);
    }
  }

  /** {@code equals} of the queries and sorts that hold a {@code float} the caller gives. */
  private static void equality() throws IOException {
    Query all = MatchAllDocsQuery.INSTANCE;
    int[] values = {0x00000000, 0x80000000, 0x7fc00000, 0xffc00000, 0x7fc00001, 0x3f000000};
    for (int a : values) {
      for (int b : values) {
        float left = Float.intBitsToFloat(a);
        float right = Float.intBitsToFloat(b);
        SortField first = new SortField("f", SortField.Type.FLOAT, false, left);
        SortField second = new SortField("f", SortField.Type.FLOAT, false, right);
        SortField third = new SortField("f", SortField.Type.DOUBLE, false, (double) left);
        SortField fourth = new SortField("f", SortField.Type.DOUBLE, false, (double) right);
        OUT.printf(
            "%08x %08x bayesian %b float %b double %b%n",
            a,
            b,
            new BayesianScoreQuery(all, 1, 0, left).equals(new BayesianScoreQuery(all, 1, 0, right)),
            first.equals(second) && first.hashCode() == second.hashCode(),
            third.equals(fourth) && third.hashCode() == fourth.hashCode());
        if (Float.isNaN(left) && Float.isNaN(right)) {
          OUT.printf(
              "%08x %08x combined %b%n",
              a,
              b,
              new CombinedFieldQuery.Builder("t")
                  .addField("f", left)
                  .build()
                  .equals(new CombinedFieldQuery.Builder("t").addField("f", right).build()));
        }
      }
    }
  }

  /**
   * Vectors whose products with their centroid overflow to infinities of both signs, so that the
   * sums are NaN. The product of the centroid with itself is finite for the first two lists only.
   */
  private static final float[][][] VECTORS = {
    {{3e38f, 3e38f}, {-3e38f, -3e38f}, {60f, -60f}},
    {{3e38f, 3e38f, 1f}, {-3e38f, -3e38f, 1f}, {60f, -90f, 1f}, {-30f, 60f, 1f}},
    {{1e30f, 1e30f}, {1e30f, -2e30f}}
  };

  /**
   * The files of quantized vectors, whose corrections hold those sums. Only a JVM without
   * assertions writes the last list: {@code VectorUtil.dotProduct} asserts a finite result.
   */
  private static void vectors() throws IOException {
    int lists =
        FloatOrderOracle.class.desiredAssertionStatus() ? VECTORS.length - 1 : VECTORS.length;
    for (int i = 0; i < lists; i++) {
      for (VectorSimilarityFunction function :
          new VectorSimilarityFunction[] {
            VectorSimilarityFunction.DOT_PRODUCT,
            VectorSimilarityFunction.MAXIMUM_INNER_PRODUCT,
            VectorSimilarityFunction.EUCLIDEAN
          }) {
        IndexWriterConfig config = new IndexWriterConfig(null);
        config.setUseCompoundFile(false);
        config.setCodec(
            new Lucene104Codec() {
              @Override
              public KnnVectorsFormat getKnnVectorsFormatForField(String field) {
                return new Lucene104ScalarQuantizedVectorsFormat();
              }
            });
        try (Directory dir = new ByteBuffersDirectory()) {
          try (IndexWriter writer = new IndexWriter(dir, config)) {
            for (float[] vector : VECTORS[i]) {
              Document doc = new Document();
              doc.add(new KnnFloatVectorField("v", vector, function));
              writer.addDocument(doc);
            }
          }
          for (String file : dir.listAll()) {
            if (file.endsWith(".veq") || file.endsWith(".vemq")) {
              try (IndexInput in = dir.openInput(file, IOContext.READONCE)) {
                // The header and the footer hold the identifier of the segment.
                CodecUtil.readIndexHeader(in);
                long end = in.length() - CodecUtil.footerLength();
                byte[] bytes = new byte[(int) (end - in.getFilePointer())];
                in.readBytes(bytes, 0, bytes.length);
                OUT.printf(
                    "%d %s %s %s%n",
                    i,
                    function,
                    file.substring(file.lastIndexOf('.')),
                    HexFormat.of().formatHex(bytes));
              }
            }
          }
        }
      }
    }
  }

  /** A query whose explanation has an {@code Integer} for its value. */
  private record Explained(int value) {
    Query query() {
      return new Query() {
        @Override
        public Weight createWeight(IndexSearcher searcher, ScoreMode scoreMode, float boost) {
          return new Weight(this) {
            @Override
            public Explanation explain(LeafReaderContext context, int doc) {
              return Explanation.match(value, "explained");
            }

            @Override
            public ScorerSupplier scorerSupplier(LeafReaderContext context) {
              return null;
            }

            @Override
            public boolean isCacheable(LeafReaderContext context) {
              return false;
            }
          };
        }

        @Override
        public String toString(String field) {
          return "explained " + value;
        }

        @Override
        public void visit(QueryVisitor visitor) {}

        @Override
        public boolean equals(Object other) {
          return this == other;
        }

        @Override
        public int hashCode() {
          return value;
        }
      };
    }
  }

  /** Prints the statistics it receives. */
  private static final class PrintingSimilarity extends Similarity {
    @Override
    public SimScorer scorer(
        float boost, CollectionStatistics collectionStats, TermStatistics... termStats) {
      OUT.printf(
          "statistics %d %d%n", collectionStats.sumTotalTermFreq(), termStats[0].totalTermFreq());
      return new SimScorer() {
        @Override
        public float score(float freq, long norm) {
          return 1;
        }
      };
    }
  }

  /** The weights of the two fields of a {@code CombinedFieldQuery}. */
  private static final float[][] FIELD_WEIGHTS = {
    {1.5f, 1.5f}, {1.3f, 2.7f}, {1 << 30, 1.9999999f}, {1.9999999f, 1 << 30}, {9e18f, 9e18f}
  };

  private static final float[][] INTERVALS = {
    {-0.3f, 0.7f}, {-0.012345f, 0.045678f}, {-1.5f, 2.25f}, {100.1f, 100.3f}
  };

  /**
   * Vectors for one bit per component. The first step of their interval has a length that is the
   * {@code float} nearest to {@code 1e-8}, which is less than the {@code double}.
   */
  private static final int[][] TINY_VECTORS = {
    {0xb22c0831, 0x32439581, 0x32ec8b44, 0xb2f33333, 0xb20f5c29},
    {0x32e3126f, 0x32d020c5, 0x32ee147b, 0x30ac0831},
    {0x32256042, 0xb0d91687, 0xb26d0e56, 0xb023d70a},
    {0x3203126f, 0xb2b33333, 0x32edd2f2, 0xb283d70a, 0xb09fbe77},
    {0x32aac083, 0xb1a3d70a, 0xb2883127},
    {0x318b4396, 0xb0978d50, 0x3265e354, 0xb2f2f1aa, 0x323851ec}
  };

  /** Expressions that mix {@code float} and {@code double} operands. */
  private static void operands() throws IOException {
    Document document = new Document();
    document.add(new StringField("f", "t", Field.Store.NO));
    document.add(new StringField("g", "t", Field.Store.NO));
    try (Directory dir = new ByteBuffersDirectory();
        DirectoryReader reader = index(dir, List.of(document))) {
      IndexSearcher searcher = new IndexSearcher(reader);
      searcher.setQueryCache(null);
      searcher.setSimilarity(new PrintingSimilarity());
      LeafReaderContext leaf = reader.leaves().get(0);
      for (float alpha : new float[] {1, 0.3f}) {
        for (float beta : new float[] {0, 0.25f}) {
          for (int i = 1; i < 100; i++) {
            List<String> log = new ArrayList<>();
            Query query = new BayesianScoreQuery(new Clause('a', 1, null, 1, log), alpha, beta);
            searcher
                .createWeight(query, ScoreMode.TOP_SCORES, 1)
                .scorerSupplier(leaf)
                .get(1)
                .setMinCompetitiveScore(i / 100f);
            OUT.printf("bayesian %s %s %d %s%n", alpha, beta, i, log);
          }
        }
      }
      for (int[] values : new int[][] {{16777217, 2}, {3, 16777219}, {3, 5}}) {
        List<Query> queries = new ArrayList<>();
        for (int value : values) {
          queries.add(new Explained(value).query());
        }
        Weight weight =
            searcher.createWeight(new DisjunctionMaxQuery(queries, 0.5f), ScoreMode.COMPLETE, 1);
        OUT.println("explanation " + weight.explain(leaf, 0).getValue());
      }
      for (float[] weights : FIELD_WEIGHTS) {
        Query query =
            new CombinedFieldQuery.Builder("t")
                .addField("f", weights[0])
                .addField("g", weights[1])
                .build();
        searcher.createWeight(query, ScoreMode.COMPLETE, 1);
      }
    }
    for (byte bits = 1; bits <= 8; bits++) {
      for (float[] interval : INTERVALS) {
        byte[] quantized = new byte[64];
        float[] centroid = new float[quantized.length];
        for (int i = 0; i < quantized.length; i++) {
          quantized[i] = (byte) ((i * 37 + 11) & ((1 << bits) - 1));
          centroid[i] = (i - 31) * 0.0173f;
        }
        float[] vector =
            OptimizedScalarQuantizer.deQuantize(
                quantized, new float[quantized.length], bits, interval[0], interval[1], centroid);
        OUT.print("dequantized " + bits);
        for (float value : vector) {
          OUT.printf(" %08x", Float.floatToRawIntBits(value));
        }
        OUT.println();
      }
    }
    for (int[] components : TINY_VECTORS) {
      float[] vector = new float[components.length];
      for (int i = 0; i < vector.length; i++) {
        vector[i] = Float.intBitsToFloat(components[i]);
      }
      byte[] quantized = new byte[vector.length];
      var result =
          new OptimizedScalarQuantizer(VectorSimilarityFunction.DOT_PRODUCT)
              .scalarQuantize(vector, quantized, (byte) 1, new float[vector.length]);
      OUT.printf(
          "quantized %08x %08x %08x %d %s%n",
          Float.floatToRawIntBits(result.lowerInterval()),
          Float.floatToRawIntBits(result.upperInterval()),
          Float.floatToRawIntBits(result.additionalCorrection()),
          result.quantizedComponentSum(),
          HexFormat.of().formatHex(quantized));
    }
  }
}
