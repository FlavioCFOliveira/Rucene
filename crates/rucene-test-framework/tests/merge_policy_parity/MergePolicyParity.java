import java.io.IOException;
import java.util.*;
import org.apache.lucene.codecs.Codec;
import org.apache.lucene.index.*;
import org.apache.lucene.search.MatchAllDocsQuery;
import org.apache.lucene.store.*;
import org.apache.lucene.tests.index.ForceMergePolicy;
import org.apache.lucene.util.InfoStream;
import org.apache.lucene.util.Version;

/** The merges each policy chooses, and its messages, over random segments. */
public class MergePolicyParity {
  static long seed;
  static long calls;

  static long bits() {
    long z = seed * 1_000_003L + calls++ + 0x9E3779B97F4A7C15L;
    z = (z ^ (z >>> 30)) * 0xBF58476D1CE4E5B9L;
    z = (z ^ (z >>> 27)) * 0x94D049BB133111EBL;
    return z ^ (z >>> 31);
  }

  static int rnd(int bound) {
    return (int) Long.remainderUnsigned(bits(), bound);
  }

  static double pick(double... values) {
    return values[rnd(values.length)];
  }

  static MergePolicy policy() {
    MergePolicy policy;
    int kind = rnd(3);
    if (kind == 2) {
      TieredMergePolicy p = new TieredMergePolicy();
      p.setMaxMergeAtOnce(2 + rnd(12));
      p.setSegmentsPerTier(2 + rnd(20) / 2.0);
      p.setFloorSegmentMB(pick(0.01, 1, 16));
      p.setMaxMergedSegmentMB(pick(5, 100, 5120));
      p.setDeletesPctAllowed(1 + rnd(50));
      p.setForceMergeDeletesPctAllowed(pick(0, 10, 50));
      p.setTargetSearchConcurrency(1 + rnd(4));
      policy = p;
    } else {
      LogMergePolicy p;
      if (kind == 0) {
        LogDocMergePolicy d = new LogDocMergePolicy();
        d.setMinMergeDocs((int) pick(0, 10, 1000));
        p = d;
      } else {
        LogByteSizeMergePolicy b = new LogByteSizeMergePolicy();
        b.setMinMergeMB(pick(0, 1, 16));
        b.setMaxMergeMB(pick(20, 200, 2048));
        if (rnd(2) == 0) {
          b.setMaxMergeMBForForcedMerge(pick(2, 20, 200));
        }
        p = b;
      }
      p.setMergeFactor(2 + rnd(10));
      p.setCalibrateSizeByDeletes(rnd(4) != 0);
      p.setTargetSearchConcurrency(1 + rnd(4));
      if (rnd(3) == 0) {
        p.setMaxMergeDocs(1 + rnd(5000));
      }
      policy = p;
    }
    policy.setNoCFSRatio(pick(0, 0.1, 1));
    if (rnd(2) == 0) {
      policy.setMaxCFSSegmentSizeMB(pick(1, 50));
    }
    return switch (rnd(8)) {
      case 0 -> new FilterMergePolicy(policy);
      case 1 -> new OneMergeWrappingMergePolicy(policy, m -> m);
      case 2 -> new SoftDeletesRetentionMergePolicy("soft", MatchAllDocsQuery::new, policy);
      case 3 -> new ForceMergePolicy(policy);
      case 4 -> rnd(4) == 0 ? NoMergePolicy.INSTANCE : policy;
      default -> policy;
    };
  }

  static void print(String op, MergePolicy.MergeSpecification spec) {
    if (spec == null) {
      System.out.println(op + " null");
      return;
    }
    System.out.println(op + " " + spec);
    for (MergePolicy.OneMerge merge : spec.merges) {
      System.out.println("  docs " + merge.totalNumDocs());
    }
  }

  static void run() throws IOException {
    Map<String, Long> lengths = new HashMap<>();
    Directory dir =
        new FilterDirectory(new ByteBuffersDirectory()) {
          @Override
          public long fileLength(String name) {
            return lengths.get(name);
          }
        };
    MergePolicy policy = policy();
    System.out.println("case " + seed + " " + policy);
    SegmentInfos infos = new SegmentInfos(Version.LATEST.major);
    Map<SegmentCommitInfo, Integer> deletes = new IdentityHashMap<>();
    Set<SegmentCommitInfo> merging = new HashSet<>();
    Map<SegmentCommitInfo, Boolean> toMerge = new HashMap<>();
    int count = rnd(4) == 0 ? rnd(4) : rnd(40);
    int deleting = rnd(4);
    int mergingOneIn = rnd(2) == 0 ? 0 : 8;
    boolean all = rnd(2) == 0;
    for (int i = 0; i < count; i++) {
      String name = "_" + Integer.toString(i, 36);
      int maxDoc = 1 + rnd(new int[] {10, 1000, 100000}[rnd(3)]);
      long bytes = (1L << (10 + rnd(21))) + rnd(1000);
      SegmentInfo info =
          new SegmentInfo(
              dir, Version.LATEST, Version.LATEST, name, maxDoc, rnd(2) == 0, false,
              Codec.getDefault(), Map.of(), new byte[16], Map.of(), null);
      String file = name + ".dat";
      lengths.put(file, bytes);
      info.setFiles(Set.of(file));
      int pending = rnd(4) < deleting ? (rnd(8) == 0 ? maxDoc : rnd(maxDoc + 1)) : 0;
      int committed = pending == 0 ? 0 : rnd(pending + 1);
      SegmentCommitInfo sci =
          new SegmentCommitInfo(info, committed, 0, -1, -1, -1, new byte[16]);
      infos.add(sci);
      deletes.put(sci, pending);
      if (mergingOneIn != 0 && rnd(mergingOneIn) == 0) {
        merging.add(sci);
      }
      if (all || rnd(8) != 0) {
        toMerge.put(sci, rnd(2) == 0);
      }
    }
    MergePolicy.MergeContext context =
        new MergePolicy.MergeContext() {
          @Override
          public int numDeletesToMerge(SegmentCommitInfo info) {
            return deletes.get(info);
          }

          @Override
          public int numDeletedDocs(SegmentCommitInfo info) {
            return deletes.get(info);
          }

          @Override
          public InfoStream getInfoStream() {
            return new InfoStream() {
              @Override
              public void message(String component, String message) {
                System.out.println(component + " " + message);
              }

              @Override
              public boolean isEnabled(String component) {
                return true;
              }

              @Override
              public void close() {}
            };
          }

          @Override
          public Set<SegmentCommitInfo> getMergingSegments() {
            return merging;
          }
        };
    print("natural", policy.findMerges(MergeTrigger.SEGMENT_FLUSH, infos, context));
    print("fullFlush", policy.findFullFlushMerges(MergeTrigger.COMMIT, infos, context));
    int max = (int) pick(1, 2, 5, Integer.MAX_VALUE);
    print("forced " + max, policy.findForcedMerges(infos, max, toMerge, context));
    print("deletes", policy.findForcedDeletesMerges(infos, context));
    for (SegmentCommitInfo info : infos) {
      System.out.println("cfs " + policy.useCompoundFile(infos, info, context));
    }
  }

  public static void main(String[] args) throws IOException {
    int cases = Integer.parseInt(args[0]);
    for (seed = 0; seed < cases; seed++) {
      calls = 0;
      run();
    }
  }
}
