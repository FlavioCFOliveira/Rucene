import java.util.Arrays;
import org.apache.lucene.search.CollectionStatistics;
import org.apache.lucene.search.Explanation;
import org.apache.lucene.search.TermStatistics;
import org.apache.lucene.search.similarities.Similarity.SimScorer;
import org.apache.lucene.search.similarities.StableTflSimilarity;
import org.apache.lucene.util.BytesRef;

/** Scores and explanations of Lucene 10.6.1's StableTflSimilarity, for similarity_scores.rs. */
public class StableTflScoresOracle {
  static final float[][] PARAMETERS = {
    {1.2f, 0.917f}, {0f, 0f}, {0.5f, 0.25f}, {Float.MIN_VALUE, Integer.MAX_VALUE}
  };
  static final float[] BOOSTS = {1f, 2.5f, 0.3f};
  static final float[] FREQS = {1f, 2f, 10f, 1000f};
  static final int[] EXPLAINED_NORMS = {0, 1, 40, 100, 200, 255};

  static TermStatistics term(int length) {
    return new TermStatistics(new BytesRef("a".repeat(length)), 3, 3);
  }

  static void report(
      StringBuilder out, String name, StableTflSimilarity sim, float boost, int... lengths) {
    TermStatistics[] terms =
        Arrays.stream(lengths)
            .mapToObj(StableTflScoresOracle::term)
            .toArray(TermStatistics[]::new);
    SimScorer scorer =
        sim.scorer(boost, new CollectionStatistics("field", 4, 4, 3003, 2000), terms);
    out.append("query ").append(name).append('\n');
    for (int norm = 0; norm < 256; norm++) {
      out.append(norm);
      for (float freq : FREQS) {
        int bits = Float.floatToIntBits(scorer.score(freq, (byte) norm));
        out.append(' ').append(Integer.toHexString(bits));
      }
      out.append('\n');
    }
    for (int norm : EXPLAINED_NORMS) {
      for (float freq : FREQS) {
        out.append(scorer.explain(Explanation.match(freq, "freq"), (byte) norm));
      }
    }
  }

  public static void main(String[] args) {
    StringBuilder out = new StringBuilder();
    for (float[] p : PARAMETERS) {
      StableTflSimilarity sim = new StableTflSimilarity(p[0], p[1]);
      out.append("similarity ").append(sim).append('\n');
      for (int length = 1; length <= 64; length++) {
        report(out, "length " + length, sim, 1f, length);
      }
      for (float boost : BOOSTS) {
        report(out, "terms boost " + boost, sim, boost, 14, 11, 1, 64, 5);
      }
    }
    System.out.print(out);
  }
}
