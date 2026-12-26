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

import java.io.BufferedWriter;
import java.io.IOException;
import java.io.OutputStreamWriter;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Objects;
import java.util.Random;
import org.apache.lucene.document.LongField;
import org.apache.lucene.document.LongPoint;
import org.apache.lucene.document.NumericDocValuesField;
import org.apache.lucene.document.SortedDocValuesField;
import org.apache.lucene.document.SortedNumericDocValuesField;
import org.apache.lucene.document.SortedSetDocValuesField;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.KnnVectorValues;
import org.apache.lucene.index.LeafReader;
import org.apache.lucene.index.LeafReaderContext;
import org.apache.lucene.index.PostingsEnum;
import org.apache.lucene.index.Term;
import org.apache.lucene.index.Terms;
import org.apache.lucene.index.TermsEnum;
import org.apache.lucene.queries.function.FunctionScoreQuery;
import org.apache.lucene.queries.spans.SpanNearQuery;
import org.apache.lucene.queries.spans.SpanQuery;
import org.apache.lucene.queries.spans.SpanTermQuery;
import org.apache.lucene.search.BooleanClause.Occur;
import org.apache.lucene.search.BooleanQuery;
import org.apache.lucene.search.BoostQuery;
import org.apache.lucene.search.BulkScorer;
import org.apache.lucene.search.ConstantScoreQuery;
import org.apache.lucene.search.ConstantScoreScorer;
import org.apache.lucene.search.ConstantScoreWeight;
import org.apache.lucene.search.DisjunctionMaxQuery;
import org.apache.lucene.search.DocAndFloatFeatureBuffer;
import org.apache.lucene.search.DocIdSetIterator;
import org.apache.lucene.search.DocIdStream;
import org.apache.lucene.search.DoubleValuesSource;
import org.apache.lucene.search.Explanation;
import org.apache.lucene.search.FieldExistsQuery;
import org.apache.lucene.search.IndexOrDocValuesQuery;
import org.apache.lucene.search.IndexSearcher;
import org.apache.lucene.search.IndexSortSortedNumericDocValuesRangeQuery;
import org.apache.lucene.search.LRUQueryCache;
import org.apache.lucene.search.LeafCollector;
import org.apache.lucene.search.LogOddsFusionQuery;
import org.apache.lucene.search.MatchAllDocsQuery;
import org.apache.lucene.search.MatchNoDocsQuery;
import org.apache.lucene.search.MultiTermQuery;
import org.apache.lucene.search.PhraseQuery;
import org.apache.lucene.search.PrefixQuery;
import org.apache.lucene.search.Query;
import org.apache.lucene.search.QueryCachingPolicy;
import org.apache.lucene.search.QueryVisitor;
import org.apache.lucene.search.RegexpQuery;
import org.apache.lucene.search.Scorable;
import org.apache.lucene.search.ScoreDoc;
import org.apache.lucene.search.ScoreMode;
import org.apache.lucene.search.Scorer;
import org.apache.lucene.search.ScorerSupplier;
import org.apache.lucene.search.SynonymQuery;
import org.apache.lucene.search.TermInSetQuery;
import org.apache.lucene.search.TermQuery;
import org.apache.lucene.search.TopDocs;
import org.apache.lucene.search.TwoPhaseIterator;
import org.apache.lucene.search.Weight;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FSDirectory;
import org.apache.lucene.util.Bits;
import org.apache.lucene.util.BytesRef;
import org.apache.lucene.util.FixedBitSet;
import org.apache.lucene.util.automaton.RegExp;

/**
 * The Java side of {@code search_differential_oracle.rs}: runs every query of a file over an index
 * Rucene wrote and prints, per query, what each way of running it does, call by call. Its Rust
 * counterpart prints the same lines.
 *
 * <p>Arguments: the index directory, the file of queries (one S-expression per line), the seed and,
 * optionally, the number of the one query whose events are printed in full.
 */
public class SearchDifferentialOracle {

  /** The events of one run: their count, their hash and the first ones. */
  static final class Log {
    private static final int HEAD = 12;
    private final boolean full;
    private long hash = 0xcbf29ce484222325L;
    private long count;
    private final StringBuilder head = new StringBuilder();

    Log(boolean full) {
      this.full = full;
    }

    void add(String event) {
      for (int i = 0; i < event.length(); ++i) {
        hash = (hash ^ event.charAt(i)) * 0x100000001b3L;
      }
      hash = (hash ^ '\n') * 0x100000001b3L;
      if (count++ < HEAD || full) {
        head.append(' ').append(event);
      }
    }

    @Override
    public String toString() {
      return count + " #" + Long.toHexString(hash) + head;
    }
  }

  /** The log the tracked iterators write to. */
  static Log log = new Log(false);

  static long digest(int[] docs, int size) {
    long hash = 0xcbf29ce484222325L;
    for (int i = 0; i < size; ++i) {
      hash = (hash ^ docs[i]) * 0x100000001b3L;
    }
    return hash;
  }

  static String digest(FixedBitSet bits, int offset) {
    int[] docs = new int[bits.cardinality()];
    int size = 0;
    for (int i = 0; i < bits.length(); ++i) {
      if (bits.get(i)) {
        docs[size++] = offset + i;
      }
    }
    return size + ":" + Long.toHexString(digest(docs, size));
  }

  public static void main(String[] args) throws Exception {
    long seed = Long.parseLong(args[2]);
    int only = args.length > 3 ? Integer.parseInt(args[3]) : -1;
    try (Directory dir = FSDirectory.open(Path.of(args[0]));
        DirectoryReader reader = DirectoryReader.open(dir);
        BufferedWriter out =
            new BufferedWriter(new OutputStreamWriter(System.out, StandardCharsets.UTF_8))) {
      List<String> lines = Files.readAllLines(Path.of(args[1]));
      if (only < 0) {
        handles(reader, seed, out);
      }
      for (int i = 0; i < lines.size(); ++i) {
        if (only >= 0 && only != i) {
          continue;
        }
        run(reader, i, lines.get(i), seed + i, only >= 0, out);
      }
    }
  }

  static void run(
      DirectoryReader reader, int n, String text, long seed, boolean full, BufferedWriter out)
      throws IOException {
    Query query = new Parser(text).query();
    out.write("Q" + n + " " + text + "\n");
    IndexSearcher plain = new IndexSearcher(reader);
    plain.setQueryCache(null);
    log = new Log(full);
    out.write("count " + plain.count(query) + " " + log + "\n");
    log = new Log(full);
    TopDocs top = plain.search(query, 10);
    for (ScoreDoc hit : top.scoreDocs) {
      log.add("h" + hit.doc + ":" + Integer.toHexString(Float.floatToIntBits(hit.score)));
    }
    out.write("top " + top.totalHits.relation() + " " + top.totalHits.value() + " " + log + "\n");
    for (ScoreMode mode :
        new ScoreMode[] {ScoreMode.COMPLETE, ScoreMode.COMPLETE_NO_SCORES, ScoreMode.TOP_SCORES}) {
      Weight weight = weight(plain, query, mode);
      out.write("bulk " + mode + " " + bulk(reader, weight, mode, null, full) + "\n");
      out.write("windows " + mode + " " + bulk(reader, weight, mode, new Random(seed), full) + "\n");
      out.write("scorer " + mode + " " + scorers(reader, weight, new Random(seed), full) + "\n");
      if (mode != ScoreMode.COMPLETE_NO_SCORES) {
        out.write("batches " + mode + " " + batches(reader, weight, new Random(seed), full) + "\n");
      }
    }
    IndexSearcher cached = new IndexSearcher(reader);
    cached.setQueryCache(new LRUQueryCache(1000, 1 << 28, context -> true, Float.POSITIVE_INFINITY));
    cached.setQueryCachingPolicy(
        new QueryCachingPolicy() {
          @Override
          public void onUse(Query query) {}

          @Override
          public boolean shouldCache(Query query) {
            return query instanceof BooleanQuery == false;
          }
        });
    for (int pass = 0; pass < 2; ++pass) {
      Weight weight = weight(cached, query, ScoreMode.COMPLETE_NO_SCORES);
      out.write(
          "cached " + pass + " "
              + bulk(reader, weight, ScoreMode.COMPLETE_NO_SCORES, null, full) + "\n");
      out.write(
          "cachedscorer " + pass + " " + scorers(reader, weight, new Random(seed), full) + "\n");
    }
    Random random = new Random(seed);
    for (int i = 0; i < 2; ++i) {
      int doc = random.nextInt(reader.maxDoc());
      log = new Log(full);
      log.add(explanation(plain.explain(query, doc), 0, text.lastIndexOf("(b ") > 0));
      out.write("explain " + doc + " " + log + "\n");
    }
  }

  /**
   * {@code Explanation#toString()} with '|' for the line ends. {@code sorted} orders the details of
   * each node: rewriting a boolean query may add its clauses in the order of a hash set, and the
   * hash of a nested boolean query is made of identity hashes, which no two runs have to share.
   */
  static String explanation(Explanation explanation, int depth, boolean sorted) {
    List<String> details = new ArrayList<>();
    for (Explanation detail : explanation.getDetails()) {
      details.add(explanation(detail, depth + 1, sorted));
    }
    if (sorted) {
      Collections.sort(details);
    }
    return "  ".repeat(depth)
        + explanation.getValue()
        + " = "
        + explanation.getDescription()
        + "|"
        + String.join("", details);
  }

  static Weight weight(IndexSearcher searcher, Query query, ScoreMode mode) throws IOException {
    Query rewritten =
        mode.needsScores()
            ? searcher.rewrite(query)
            : searcher.rewrite(new ConstantScoreQuery(query));
    return searcher.createWeight(rewritten, mode, 1f);
  }

  /** Logs every call it receives, with the scores when the score mode has them. */
  static final class LoggingCollector implements LeafCollector {
    private final ScoreMode mode;
    private Scorable scorer;
    private int collected;
    private float minCompetitive;

    LoggingCollector(ScoreMode mode) {
      this.mode = mode;
    }

    @Override
    public void setScorer(Scorable scorer) throws IOException {
      this.scorer = scorer;
      if (mode == ScoreMode.TOP_SCORES && minCompetitive > 0) {
        scorer.setMinCompetitiveScore(minCompetitive);
      }
    }

    @Override
    public void collect(int doc) throws IOException {
      if (mode.needsScores() == false) {
        log.add("c" + doc);
        return;
      }
      float score = scorer.score();
      log.add("c" + doc + ":" + Integer.toHexString(Float.floatToIntBits(score)));
      if (mode == ScoreMode.TOP_SCORES && ++collected % 16 == 0 && score > minCompetitive) {
        minCompetitive = score;
        scorer.setMinCompetitiveScore(minCompetitive);
      }
    }

    @Override
    public void collectRange(int min, int max) throws IOException {
      log.add("r" + min + "-" + max);
    }

    @Override
    public void collect(DocIdStream stream) throws IOException {
      int[] docs = new int[1 << 16];
      int size = 0;
      int[] buffer = new int[64];
      for (int n = stream.intoArray(buffer); n != 0; n = stream.intoArray(buffer)) {
        System.arraycopy(buffer, 0, docs, size, n);
        size += n;
      }
      log.add("s" + size + ":" + Long.toHexString(digest(docs, size)));
    }
  }

  /** The bulk scorer of each leaf, over the whole leaf or over random windows. */
  static Log bulk(
      DirectoryReader reader, Weight weight, ScoreMode mode, Random random, boolean full)
      throws IOException {
    log = new Log(full);
    for (LeafReaderContext context : reader.leaves()) {
      BulkScorer scorer = weight.bulkScorer(context);
      if (scorer == null) {
        log.add("null");
        continue;
      }
      log.add("cost" + scorer.cost());
      LoggingCollector collector = new LoggingCollector(mode);
      Bits liveDocs = context.reader().getLiveDocs();
      int maxDoc = context.reader().maxDoc();
      int min = 0;
      while (min < maxDoc) {
        int max = random == null ? maxDoc : Math.min(maxDoc, min + 1 + random.nextInt(6000));
        int next = scorer.score(collector, liveDocs, min, max);
        log.add("n" + next);
        min = max;
      }
    }
    return log;
  }

  /** The scorer of each leaf, moved by a random sequence of calls. */
  static Log scorers(DirectoryReader reader, Weight weight, Random random, boolean full)
      throws IOException {
    log = new Log(full);
    for (LeafReaderContext context : reader.leaves()) {
      int maxDoc = context.reader().maxDoc();
      for (int approximation = 0; approximation < 2; ++approximation) {
        Scorer scorer = weight.scorer(context);
        if (scorer == null) {
          log.add("null");
          continue;
        }
        TwoPhaseIterator twoPhase = scorer.twoPhaseIterator();
        log.add("cost" + scorer.iterator().cost());
        if (approximation == 0) {
          walk(scorer.iterator(), maxDoc, random);
        } else if (twoPhase != null) {
          log.add("match" + Integer.toHexString(Float.floatToIntBits(twoPhase.matchCost())));
          log.add("cost" + twoPhase.approximation().cost());
          walk(twoPhase, maxDoc, random);
        }
      }
    }
    return log;
  }

  static void move(DocIdSetIterator iterator, Random random) throws IOException {
    int doc =
        switch (random.nextInt(4)) {
          case 0 -> iterator.advance(iterator.docID() + 1 + random.nextInt(300));
          case 1 -> iterator.advance(iterator.docID() + 1 + random.nextInt(3000));
          default -> iterator.nextDoc();
        };
    log.add("d" + doc);
  }

  static void walk(DocIdSetIterator iterator, int maxDoc, Random random) throws IOException {
    move(iterator, random);
    for (int i = 0; i < 300 && iterator.docID() != DocIdSetIterator.NO_MORE_DOCS; ++i) {
      int doc = iterator.docID();
      int upTo = Math.min(maxDoc, doc + 1 + random.nextInt(random.nextBoolean() ? 100 : 6000));
      switch (random.nextInt(8)) {
        case 0 -> {
          FixedBitSet bits = new FixedBitSet(upTo - doc);
          iterator.intoBitSet(upTo, bits, doc);
          log.add("b" + digest(bits, doc) + ">" + iterator.docID());
        }
        case 1 -> {
          int[] docs = new int[1 + random.nextInt(600)];
          int size = iterator.intoArray(upTo, docs);
          log.add("a" + size + ":" + Long.toHexString(digest(docs, size)) + ">" + iterator.docID());
        }
        case 2, 3 -> log.add("e" + iterator.docIDRunEnd());
        default -> move(iterator, random);
      }
    }
  }

  static void walk(TwoPhaseIterator twoPhase, int maxDoc, Random random) throws IOException {
    DocIdSetIterator approximation = twoPhase.approximation();
    move(approximation, random);
    for (int i = 0; i < 300 && approximation.docID() != DocIdSetIterator.NO_MORE_DOCS; ++i) {
      int doc = approximation.docID();
      int upTo = Math.min(maxDoc, doc + 1 + random.nextInt(random.nextBoolean() ? 100 : 6000));
      switch (random.nextInt(6)) {
        case 0 -> {
          FixedBitSet bits = new FixedBitSet(upTo - doc);
          twoPhase.intoBitSet(upTo, bits, doc);
          log.add("b" + digest(bits, doc) + ">" + approximation.docID());
        }
        case 1 -> {
          FixedBitSet bits = new FixedBitSet(upTo - doc);
          for (int bit = 0; bit < bits.length(); ++bit) {
            if (random.nextInt(3) != 0) {
              bits.set(bit);
            }
          }
          twoPhase.applyMask(upTo, bits, doc);
          log.add("m" + digest(bits, doc) + ">" + approximation.docID());
        }
        default -> {
          boolean matches = twoPhase.matches();
          log.add("?" + matches);
          if (matches) {
            log.add("e" + twoPhase.docIDRunEnd());
          }
          log.add("e" + approximation.docIDRunEnd());
          move(approximation, random);
        }
      }
    }
  }

  /** The batches of {@code Scorer#nextDocsAndScores}. */
  static Log batches(DirectoryReader reader, Weight weight, Random random, boolean full)
      throws IOException {
    log = new Log(full);
    for (LeafReaderContext context : reader.leaves()) {
      Scorer scorer = weight.scorer(context);
      if (scorer == null) {
        log.add("null");
        continue;
      }
      int maxDoc = context.reader().maxDoc();
      Bits liveDocs = context.reader().getLiveDocs();
      DocAndFloatFeatureBuffer buffer = new DocAndFloatFeatureBuffer();
      scorer.iterator().nextDoc();
      while (scorer.docID() != DocIdSetIterator.NO_MORE_DOCS) {
        int upTo = Math.min(maxDoc, scorer.docID() + 1 + random.nextInt(6000));
        scorer.nextDocsAndScores(upTo, liveDocs, buffer);
        long scores = 0;
        for (int i = 0; i < buffer.size; ++i) {
          scores = scores * 31 + Float.floatToIntBits(buffer.features[i]);
        }
        log.add(
            "n" + buffer.size + ":" + Long.toHexString(digest(buffer.docs, buffer.size)) + ":"
                + Long.toHexString(scores) + ">" + scorer.docID());
      }
    }
    return log;
  }

  /** The iterators of the index: postings, impacts, doc values, norms and vectors. */
  static void handles(DirectoryReader reader, long seed, BufferedWriter out) throws IOException {
    for (LeafReaderContext context : reader.leaves()) {
      LeafReader leaf = context.reader();
      for (String term : new String[] {"tag t0", "tag t1", "tag t2", "body w0", "body w5"}) {
        String[] parts = term.split(" ");
        for (int flags :
            new int[] {PostingsEnum.NONE, PostingsEnum.FREQS, PostingsEnum.POSITIONS}) {
          for (boolean impacts : new boolean[] {false, true}) {
            if (impacts && flags == PostingsEnum.NONE && term.startsWith("body")) {
              continue; // impacts cannot move without frequencies
            }
            log = new Log(false);
            Terms terms = leaf.terms(parts[0]);
            TermsEnum termsEnum = terms == null ? null : terms.iterator();
            if (termsEnum == null || termsEnum.seekExact(new BytesRef(parts[1])) == false) {
              log.add("null");
            } else {
              DocIdSetIterator iterator =
                  impacts ? termsEnum.impacts(flags) : termsEnum.postings(null, flags);
              log.add("cost" + iterator.cost());
              walk(iterator, leaf.maxDoc(), new Random(seed));
            }
            out.write("postings " + term + " " + flags + " " + impacts + " " + log + "\n");
          }
        }
      }
      handle("n", leaf.getNumericDocValues("n"), leaf, seed, out);
      handle("nu", leaf.getNumericDocValues("nu"), leaf, seed, out);
      handle("ns", leaf.getSortedNumericDocValues("ns"), leaf, seed, out);
      handle("s", leaf.getSortedDocValues("s"), leaf, seed, out);
      handle("ss", leaf.getSortedSetDocValues("ss"), leaf, seed, out);
      handle("bin", leaf.getBinaryDocValues("bin"), leaf, seed, out);
      handle("body", leaf.getNormValues("body"), leaf, seed, out);
      for (String field : new String[] {"v", "vd"}) {
        KnnVectorValues values = leaf.getFloatVectorValues(field);
        handle(field, values == null ? null : values.iterator(), leaf, seed, out);
      }
      KnnVectorValues values = leaf.getByteVectorValues("bv");
      handle("bv", values == null ? null : values.iterator(), leaf, seed, out);
    }
  }

  static void handle(
      String name, DocIdSetIterator iterator, LeafReader leaf, long seed, BufferedWriter out)
      throws IOException {
    log = new Log(false);
    if (iterator == null) {
      log.add("null");
    } else {
      log.add("cost" + iterator.cost());
      walk(iterator, leaf.maxDoc(), new Random(seed));
    }
    out.write("values " + name + " " + log + "\n");
  }

  /** Builds a query from its S-expression. */
  static final class Parser {
    private final String[] tokens;
    private int next;

    Parser(String text) {
      tokens = text.replace("(", " ( ").replace(")", " ) ").trim().split(" +");
    }

    private String token() {
      return tokens[next++];
    }

    private long number() {
      return Long.parseLong(token());
    }

    private boolean more() {
      return tokens[next].equals(")") == false;
    }

    private BytesRef bound() {
      String text = token();
      return text.equals("*") ? null : new BytesRef(text);
    }

    private List<BytesRef> values() {
      List<BytesRef> values = new ArrayList<>();
      while (more()) {
        values.add(new BytesRef(token()));
      }
      return values;
    }

    private long[] numbers() {
      List<Long> values = new ArrayList<>();
      while (more()) {
        values.add(number());
      }
      return values.stream().mapToLong(Long::longValue).toArray();
    }

    private List<Query> queries() throws IOException {
      List<Query> queries = new ArrayList<>();
      while (more()) {
        queries.add(query());
      }
      return queries;
    }

    Query query() throws IOException {
      expect("(");
      Query query = body(token());
      expect(")");
      return query;
    }

    private void expect(String token) {
      if (token().equals(token) == false) {
        throw new IllegalArgumentException("expected " + token + " before token " + next);
      }
    }

    private Query body(String head) throws IOException {
      switch (head) {
        case "all":
          return MatchAllDocsQuery.INSTANCE;
        case "none":
          return new MatchNoDocsQuery("none");
        case "t":
          return new TermQuery(new Term(token(), token()));
        case "pt":
          return LongPoint.newRangeQuery(token(), number(), number());
        case "pt2":
          return LongPoint.newRangeQuery(
              token(), new long[] {number(), number()}, new long[] {number(), number()});
        case "lf":
          return LongField.newRangeQuery(token(), number(), number());
        case "dv":
          return NumericDocValuesField.newSlowRangeQuery(token(), number(), number());
        case "dvs":
          return NumericDocValuesField.newSlowSetQuery(token(), numbers());
        case "mdv":
          return SortedNumericDocValuesField.newSlowRangeQuery(token(), number(), number());
        case "mdvs":
          return SortedNumericDocValuesField.newSlowSetQuery(token(), numbers());
        case "sr":
          return SortedDocValuesField.newSlowRangeQuery(
              token(), bound(), bound(), number() == 1, number() == 1);
        case "ssr":
          return SortedSetDocValuesField.newSlowRangeQuery(
              token(), bound(), bound(), number() == 1, number() == 1);
        case "sq":
          return SortedDocValuesField.newSlowSetQuery(token(), values());
        case "ssq":
          return SortedSetDocValuesField.newSlowSetQuery(token(), values());
        case "iodv":
          {
            String field = token();
            long min = number();
            long max = number();
            return new IndexOrDocValuesQuery(
                LongPoint.newRangeQuery(field, min, max),
                SortedNumericDocValuesField.newSlowRangeQuery(field, min, max));
          }
        case "issn":
          {
            String field = token();
            long min = number();
            long max = number();
            return new IndexSortSortedNumericDocValuesRangeQuery(
                field,
                min,
                max,
                SortedNumericDocValuesField.newSlowRangeQuery(field, min, max));
          }
        case "ph":
          return new PhraseQuery((int) number(), token(), token(), token());
        case "syn":
          {
            String field = token();
            return new SynonymQuery.Builder(field)
                .addTerm(new Term(field, token()))
                .addTerm(new Term(field, token()))
                .build();
          }
        case "pre":
          return new PrefixQuery(new Term(token(), token()));
        case "re":
          return new RegexpQuery(new Term(token(), token()));
        case "nfa":
          return new RegexpQuery(
              new Term(token(), token()),
              RegExp.ALL,
              0,
              RegexpQuery.DEFAULT_PROVIDER,
              0,
              MultiTermQuery.CONSTANT_SCORE_BLENDED_REWRITE,
              false);
        case "tis":
          return new TermInSetQuery(token(), values());
        case "ex":
          return new FieldExistsQuery(token());
        case "cs":
          return new ConstantScoreQuery(query());
        case "bo":
          return new BoostQuery(query(), number() / 4f);
        case "dm":
          return new DisjunctionMaxQuery(queries(), 0.25f);
        case "lo":
          return new LogOddsFusionQuery(queries(), 0.5f);
        case "fs":
          return new FunctionScoreQuery(query(), DoubleValuesSource.fromLongField("n"));
        case "sn":
          return span(head);
        case "trk":
          return new Tracked(
              token(), (int) number(), (int) number(), number(), (int) number(), number());
        case "b":
          {
            BooleanQuery.Builder builder = new BooleanQuery.Builder();
            builder.setMinimumNumberShouldMatch((int) number());
            while (more()) {
              Occur occur =
                  switch (token()) {
                    case "M" -> Occur.MUST;
                    case "F" -> Occur.FILTER;
                    case "S" -> Occur.SHOULD;
                    case "N" -> Occur.MUST_NOT;
                    default -> throw new IllegalArgumentException("not an occur");
                  };
              builder.add(query(), occur);
            }
            return builder.build();
          }
        default:
          throw new IllegalArgumentException("no query " + head);
      }
    }

    /** A term of the field "body", or {@code (sn slop inOrder span...)}. */
    private SpanQuery span(String head) {
      if (head.equals("sn") == false) {
        return new SpanTermQuery(new Term("body", head));
      }
      int slop = (int) number();
      boolean inOrder = number() == 1;
      List<SpanQuery> clauses = new ArrayList<>();
      while (more()) {
        String token = token();
        if (token.equals("(")) {
          clauses.add(span(token()));
          expect(")");
        } else {
          clauses.add(span(token));
        }
      }
      return new SpanNearQuery(clauses.toArray(new SpanQuery[0]), slop, inOrder);
    }
  }

  /**
   * Matches the documents whose ID modulo {@code mod} is {@code rest}, and logs every call to its
   * iterator. With a {@code twoPhaseMod}, a two-phase iterator confirms the multiples of it.
   */
  static final class Tracked extends Query {
    private final String id;
    private final int mod;
    private final int rest;
    private final long cost;
    private final int twoPhaseMod;
    private final long matchCost;

    Tracked(String id, int mod, int rest, long cost, int twoPhaseMod, long matchCost) {
      this.id = id;
      this.mod = mod;
      this.rest = rest;
      this.cost = cost;
      this.twoPhaseMod = twoPhaseMod;
      this.matchCost = matchCost;
    }

    @Override
    public Weight createWeight(IndexSearcher searcher, ScoreMode scoreMode, float boost) {
      return new ConstantScoreWeight(this, boost) {
        @Override
        public ScorerSupplier scorerSupplier(LeafReaderContext context) {
          float score = score();
          int maxDoc = context.reader().maxDoc();
          return new ScorerSupplier() {
            @Override
            public Scorer get(long leadCost) {
              DocIdSetIterator iterator = iterator(maxDoc);
              if (twoPhaseMod == 0) {
                return new ConstantScoreScorer(score, scoreMode, iterator);
              }
              return new ConstantScoreScorer(
                  score,
                  scoreMode,
                  new TwoPhaseIterator(iterator) {
                    @Override
                    public boolean matches() {
                      log.add(id + "?" + approximation.docID());
                      return approximation.docID() % twoPhaseMod == 0;
                    }

                    @Override
                    public float matchCost() {
                      return matchCost;
                    }
                  });
            }

            @Override
            public long cost() {
              return cost;
            }
          };
        }

        @Override
        public boolean isCacheable(LeafReaderContext context) {
          return false;
        }
      };
    }

    private DocIdSetIterator iterator(int maxDoc) {
      return new DocIdSetIterator() {
        private int doc = -1;

        @Override
        public int docID() {
          return doc;
        }

        @Override
        public int nextDoc() {
          log.add(id + "+");
          return moveTo(doc + 1);
        }

        @Override
        public int advance(int target) {
          log.add(id + ">" + target);
          return moveTo(target);
        }

        private int moveTo(int target) {
          if (target >= maxDoc) {
            return doc = NO_MORE_DOCS;
          }
          doc = target + Math.floorMod(rest - target, mod);
          return doc = doc >= maxDoc ? NO_MORE_DOCS : doc;
        }

        @Override
        public long cost() {
          return cost;
        }
      };
    }

    @Override
    public void visit(QueryVisitor visitor) {
      visitor.visitLeaf(this);
    }

    @Override
    public String toString(String field) {
      return "tracked " + id;
    }

    @Override
    public boolean equals(Object other) {
      return sameClassAs(other) && id.equals(((Tracked) other).id);
    }

    @Override
    public int hashCode() {
      return Objects.hash(classHash(), id);
    }
  }
}
