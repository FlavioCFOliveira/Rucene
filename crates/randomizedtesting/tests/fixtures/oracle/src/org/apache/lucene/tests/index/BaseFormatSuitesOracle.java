package org.apache.lucene.tests.index;

import java.io.File;
import java.io.PrintWriter;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import org.junit.runner.Description;
import org.junit.runner.JUnitCore;
import org.junit.runner.Request;
import org.junit.runner.Result;
import org.junit.runner.notification.Failure;
import org.junit.runner.notification.RunListener;

/**
 * The seeded-draw oracle of rmp #351: runs {@link TestPostingsSuiteDraws} (the inherited cases of
 * {@code BaseIndexFileFormatTestCase} and {@code BasePostingsFormatTestCase} on {@code
 * TestUtil.alwaysPostingsFormat(new Lucene104PostingsFormat())}) and {@link
 * TestStoredFieldsSuiteDraws} (those of {@code BaseStoredFieldsFormatTestCase} on {@code
 * TestUtil.getDefaultCodec()}), and the term vectors, norms, compound, live docs and doc values
 * suites ({@link TestTermVectorsSuiteDraws}, {@link TestNormsSuiteDraws}, {@link
 * TestCompoundSuiteDraws}, {@link TestLiveDocsSuiteDraws}, {@link TestDocValuesSuiteDraws}, each on
 * {@code TestUtil.getDefaultCodec()}), and the points, kNN vectors, field infos, segment infos,
 * merge policy, CheckIndex and threaded suites (rmp #354, #355: {@link TestPointsSuiteDraws},
 * {@link TestKnnVectorsSuiteDraws}, {@link TestFieldInfosSuiteDraws}, {@link
 * TestSegmentInfosSuiteDraws}, {@code org.apache.lucene.index.TestMergePolicySuiteDraws}, {@link
 * TestCheckIndexSuiteDraws}, {@link TestThreadedSuiteDraws}, each with the members of the core
 * subclass it names) with {@code JUnitCore} on fixed master seeds and writes {@code
 * <out>/rucene-test-framework/base_postings_draws.tsv}, {@code base_stored_fields_draws.tsv},
 * {@code base_term_vectors_draws.tsv}, {@code base_norms_draws.tsv}, {@code
 * base_compound_draws.tsv}, {@code base_live_docs_draws.tsv} and {@code base_doc_values_draws.tsv},
 * {@code base_points_draws.tsv}, {@code base_knn_vectors_draws.tsv}, {@code
 * base_field_infos_draws.tsv}, {@code base_segment_infos_draws.tsv}, {@code
 * base_merge_policy_draws.tsv}, {@code base_check_index_draws.tsv} and {@code threaded_draws.tsv}
 * (further arguments name the files to write; all of them when there are none): per seed,
 * the {@code #counts} row, one row per test with the next {@code random().nextLong()} of its
 * randomness after the test, the class row with the next draw of the class randomness, and one row
 * per failure or assumption failure (class and first line of the message). Rows are sorted within a
 * seed, as the runner shuffles the test order. {@code base_doc_values_draws.tsv} also has, per
 * test, an {@code alt} row for each other {@code next} value Lucene gives on that seed under the
 * merge delays of {@link #MERGE_DELAYS_MS}.
 */
public class BaseFormatSuitesOracle {
  static final String[] SEEDS = {"DEADBEEF", "1", "C0FFEE"};
  static final String[] PROPERTIES = {"os.arch", "os.version", "java.vendor", "java.runtime.version"};
  public static final List<String> DRAWS = Collections.synchronizedList(new ArrayList<>());

  static String firstLine(String s) {
    String v = String.valueOf(s);
    int nl = v.indexOf('\n');
    return (nl < 0 ? v : v.substring(0, nl)).replace("\t", "\\t").replace("\r", "");
  }

  /** The file names further arguments select; all files when there are none. */
  static java.util.Set<String> only = Collections.emptySet();

  public static void main(String[] args) throws Exception {
    File out = new File(args[0], "rucene-test-framework");
    out.mkdirs();
    if (args.length > 1) {
      only = new java.util.HashSet<>(java.util.Arrays.asList(args).subList(1, args.length));
    }
    write(
        new File(out, "base_postings_draws.tsv"),
        TestPostingsSuiteDraws.class,
        "TestPostingsSuiteDraws");
    write(
        new File(out, "base_stored_fields_draws.tsv"),
        TestStoredFieldsSuiteDraws.class,
        "TestStoredFieldsSuiteDraws");
    write(
        new File(out, "base_term_vectors_draws.tsv"),
        TestTermVectorsSuiteDraws.class,
        "TestTermVectorsSuiteDraws");
    write(new File(out, "base_norms_draws.tsv"), TestNormsSuiteDraws.class, "TestNormsSuiteDraws");
    write(
        new File(out, "base_compound_draws.tsv"),
        TestCompoundSuiteDraws.class,
        "TestCompoundSuiteDraws");
    write(
        new File(out, "base_live_docs_draws.tsv"),
        TestLiveDocsSuiteDraws.class,
        "TestLiveDocsSuiteDraws");
    write(
        new File(out, "base_doc_values_draws.tsv"),
        TestDocValuesSuiteDraws.class,
        "TestDocValuesSuiteDraws",
        true);
    write(new File(out, "base_points_draws.tsv"), TestPointsSuiteDraws.class, "TestPointsSuiteDraws");
    write(
        new File(out, "base_knn_vectors_draws.tsv"),
        TestKnnVectorsSuiteDraws.class,
        "TestKnnVectorsSuiteDraws");
    write(
        new File(out, "base_field_infos_draws.tsv"),
        TestFieldInfosSuiteDraws.class,
        "TestFieldInfosSuiteDraws");
    write(
        new File(out, "base_segment_infos_draws.tsv"),
        TestSegmentInfosSuiteDraws.class,
        "TestSegmentInfosSuiteDraws");
    write(
        new File(out, "base_merge_policy_draws.tsv"),
        org.apache.lucene.index.TestMergePolicySuiteDraws.class,
        "TestMergePolicySuiteDraws");
    write(
        new File(out, "base_check_index_draws.tsv"),
        TestCheckIndexSuiteDraws.class,
        "TestCheckIndexSuiteDraws");
    write(new File(out, "threaded_draws.tsv"), TestThreadedSuiteDraws.class, "TestThreadedSuiteDraws");
  }

  static void write(File file, Class<?> suite, String name) throws Exception {
    write(file, suite, name, false);
  }

  /**
   * The merge delays, in milliseconds, of the first pass of the sweep that records Lucene's
   * legitimate alternative draws: the oracle's shadow {@code ConcurrentMergeScheduler} (directory
   * {@code shadow/}, on this class's class path alone) makes each merge wait that long when the
   * system property {@code rucene.oracle.mergeDelayMs} is positive. A background merge that is not
   * a full-flush merge ({@code MergePolicy.findFullFlushMerges}, MergePolicy.java:704-728) races
   * {@code getReader()}, so the segments a test reads, and the draws it makes per segment (for
   * example BaseDocValuesFormatTestCase.java:747-764), depend on that timing in Lucene itself. The
   * first pass runs the whole suite at these delays ({@link #RUNS_PER_DELAY} runs each) to find
   * the tests whose draw changes; on a sweep of 0 to 1000 ms, 10 and 25 straddle the first change
   * of layout, 75, 150 and 200 gave no value 50, 100 and 300 did not, and 1000 gave values that
   * differ from run to run at that one delay.
   */
  static final long[] MERGE_DELAYS_MS = {0, 10, 25, 50, 100, 300, 500};

  /**
   * The second pass: each test whose draw changed in the first pass runs alone at every multiple
   * of this step up to {@link #FINE_DELAY_MAX_MS}. The layouts of a test occupy narrow windows of
   * delay (DEADBEEF {@code testNumericDocValuesWithSkipperMedium}: -8802557714720680377 up to
   * 260 ms, -3674688692525577827 at 270 and 280 ms, -5076162335378912847 from 290 ms), which the
   * first pass alone misses, and Rucene, whose merges run at another speed, reaches them at other
   * delays (that value at 300 ms).
   */
  static final long FINE_DELAY_STEP_MS = 5;

  /** The longest delay of the second pass, the longest of the first. */
  static final long FINE_DELAY_MAX_MS = 500;

  /** The runs per delay of the first pass (the first run at 0 ms is the baseline). */
  static final int RUNS_PER_DELAY = 2;

  static final String MERGE_DELAY_PROPERTY = "rucene.oracle.mergeDelayMs";

  /**
   * Writes the rows of {@code suite} on {@link #SEEDS}. With {@code sweep}, the baseline run
   * (Lucene's own timing) is followed by {@link #RUNS_PER_DELAY} runs of the suite per delay of
   * {@link #MERGE_DELAYS_MS}, then by runs of each test whose draw changed alone at every {@link
   * #FINE_DELAY_STEP_MS} ms up to {@link #FINE_DELAY_MAX_MS}; each {@code next} value a run gives
   * that differs from the baseline one is written as an {@code alt} row of that test ({@code
   * <seed> <method> alt <value>}). Every other row must be the same in every run.
   */
  static void write(File file, Class<?> suite, String name, boolean sweep) throws Exception {
    if (!only.isEmpty() && !only.contains(file.getName())) {
      return;
    }
    try (PrintWriter w = new PrintWriter(file, "UTF-8")) {
      w.println(
          "# seed\tmethod\tkind\tvalue (BaseFormatSuitesOracle, Lucene "
              + org.apache.lucene.util.Version.LATEST
              + ", JDK 25): "
              + name
              + ", next random().nextLong() after each test and the class");
      if (sweep) {
        StringBuilder delays = new StringBuilder();
        for (long d : MERGE_DELAYS_MS) {
          delays.append(delays.length() == 0 ? "" : ",").append(d);
        }
        w.println(
            "# merge delays (ms)\tsuite at "
                + delays
                + " ("
                + RUNS_PER_DELAY
                + " runs each), then each changed test alone at every "
                + FINE_DELAY_STEP_MS
                + " ms up to "
                + FINE_DELAY_MAX_MS
                + "\t(alt rows: the other next values Lucene gives under them)");
      }
      // The JVM properties IndexWriter.setDiagnostics records in every .si: they set segment
      // sizes, hence TieredMergePolicy's merge order and the draws; the Rust suites run under them.
      for (String key : PROPERTIES) {
        w.println("# property\t" + key + "\t" + System.getProperty(key));
      }
      for (String seed : SEEDS) {
        System.clearProperty(MERGE_DELAY_PROPERTY);
        List<String> rows = run(Request.aClass(suite), seed);
        if (sweep) {
          rows.addAll(alternatives(suite, seed, rows));
        }
        Collections.sort(rows);
        for (String row : rows) {
          w.println(seed + "\t" + row);
        }
      }
      System.clearProperty("tests.seed");
    }
  }

  /**
   * The {@code alt} rows of {@code seed}: the {@code next} values, other than those of {@code
   * baseline}, that the runs under the merge delays of both passes give.
   */
  static List<String> alternatives(Class<?> suite, String seed, List<String> baseline)
      throws Exception {
    java.util.Map<String, String> next = new java.util.HashMap<>();
    java.util.Set<String> fixed = new java.util.TreeSet<>();
    for (String row : baseline) {
      String[] f = row.split("\t", -1);
      if (f.length == 3 && f[1].equals("next")) {
        next.put(f[0], f[2]);
      } else {
        fixed.add(row);
      }
    }
    java.util.Set<String> alt = new java.util.TreeSet<>();
    try {
      for (long delay : MERGE_DELAYS_MS) {
        for (int i = delay == 0 ? 1 : 0; i < RUNS_PER_DELAY; i++) {
          System.setProperty(MERGE_DELAY_PROPERTY, Long.toString(delay));
          java.util.Set<String> other = new java.util.TreeSet<>();
          for (String row : run(Request.aClass(suite), seed)) {
            String[] f = row.split("\t", -1);
            if (f.length == 3 && f[1].equals("next") && next.containsKey(f[0])) {
              if (!f[2].equals(next.get(f[0]))) {
                alt.add(f[0] + "\talt\t" + f[2]);
              }
            } else {
              other.add(row);
            }
          }
          if (!other.equals(fixed)) {
            throw new IllegalStateException(
                "seed "
                    + seed
                    + ", merge delay "
                    + delay
                    + " ms: rows other than next values differ: "
                    + other
                    + " vs "
                    + fixed);
          }
        }
      }
      java.util.Set<String> changed = new java.util.TreeSet<>();
      for (String row : alt) {
        changed.add(row.substring(0, row.indexOf('\t')));
      }
      for (String method : changed) {
        if (method.startsWith("#")) {
          continue;
        }
        for (long delay = 0; delay <= FINE_DELAY_MAX_MS; delay += FINE_DELAY_STEP_MS) {
          System.setProperty(MERGE_DELAY_PROPERTY, Long.toString(delay));
          String value = null;
          for (String row : run(Request.method(suite, method), seed)) {
            String[] f = row.split("\t", -1);
            if (f[0].equals(method) && f[1].equals("next")) {
              value = f[2];
            } else if (f[0].equals(method)
                || (f[0].equals("#counts") && !f[1].endsWith(" fail=0 assume=0"))) {
              throw new IllegalStateException(
                  "seed " + seed + ", " + method + ", merge delay " + delay + " ms: " + row);
            }
          }
          if (value == null) {
            throw new IllegalStateException(
                "seed " + seed + ", " + method + ", merge delay " + delay + " ms: no draw");
          }
          if (!value.equals(next.get(method))) {
            alt.add(method + "\talt\t" + value);
          }
        }
      }
    } finally {
      System.clearProperty(MERGE_DELAY_PROPERTY);
    }
    return new ArrayList<>(alt);
  }

  /**
   * One run of {@code request} on {@code seed}: the draws, failures, assumption failures and the
   * {@code #counts} row, unsorted.
   */
  static List<String> run(Request request, String seed) {
    System.setProperty("tests.seed", seed);
    DRAWS.clear();
    List<String> events = Collections.synchronizedList(new ArrayList<>());
    JUnitCore core = new JUnitCore();
    core.addListener(
        new RunListener() {
          @Override
          public void testFailure(Failure f) {
            Throwable t = f.getException();
            events.add(
                f.getDescription().getMethodName()
                    + "\tF\t"
                    + t.getClass().getName()
                    + ": "
                    + firstLine(t.getMessage()));
          }

          @Override
          public void testAssumptionFailure(Failure f) {
            events.add(f.getDescription().getMethodName() + "\tA\t" + firstLine(f.getMessage()));
          }
        });
    Result r = core.run(request);
    List<String> rows = new ArrayList<>(DRAWS);
    rows.addAll(events);
    rows.add(
        "#counts\trun="
            + r.getRunCount()
            + " fail="
            + r.getFailureCount()
            + " assume="
            + r.getAssumptionFailureCount()
            + "\t-");
    return rows;
  }
}
