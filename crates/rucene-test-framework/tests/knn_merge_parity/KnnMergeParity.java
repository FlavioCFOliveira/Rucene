import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HexFormat;
import java.util.List;
import java.util.TreeSet;
import org.apache.lucene.codecs.KnnVectorsFormat;
import org.apache.lucene.codecs.hnsw.DefaultFlatVectorScorer;
import org.apache.lucene.codecs.lucene104.Lucene104HnswScalarQuantizedVectorsFormat;
import org.apache.lucene.codecs.lucene99.Lucene99HnswVectorsFormat;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.KnnByteVectorField;
import org.apache.lucene.document.KnnFloatVectorField;
import org.apache.lucene.document.NumericDocValuesField;
import org.apache.lucene.document.StringField;
import org.apache.lucene.index.ByteVectorValues;
import org.apache.lucene.index.CheckIndex;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.FloatVectorValues;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.KnnVectorValues;
import org.apache.lucene.index.LeafReader;
import org.apache.lucene.index.NoMergePolicy;
import org.apache.lucene.index.SegmentCommitInfo;
import org.apache.lucene.index.SegmentInfos;
import org.apache.lucene.index.SerialMergeScheduler;
import org.apache.lucene.index.Term;
import org.apache.lucene.index.TieredMergePolicy;
import org.apache.lucene.index.VectorSimilarityFunction;
import org.apache.lucene.internal.hppc.IntCursor;
import org.apache.lucene.internal.hppc.IntHashSet;
import org.apache.lucene.search.IndexSearcher;
import org.apache.lucene.search.KnnByteVectorQuery;
import org.apache.lucene.search.KnnFloatVectorQuery;
import org.apache.lucene.search.Query;
import org.apache.lucene.search.ScoreDoc;
import org.apache.lucene.search.Sort;
import org.apache.lucene.search.SortField;
import org.apache.lucene.search.TaskExecutor;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FSDirectory;
import org.apache.lucene.tests.util.TestUtil;
import org.apache.lucene.util.FixedBitSet;
import org.apache.lucene.util.InfoStream;
import org.apache.lucene.util.hnsw.HnswConcurrentMergeBuilder;
import org.apache.lucene.util.hnsw.HnswGraph;
import org.apache.lucene.util.hnsw.HnswGraphBuilder;
import org.apache.lucene.util.hnsw.InitializedHnswGraphBuilder;
import org.apache.lucene.util.hnsw.NeighborArray;
import org.apache.lucene.util.hnsw.OnHeapHnswGraph;
import org.apache.lucene.util.hnsw.RandomVectorScorerSupplier;
import org.apache.lucene.util.hnsw.UpdateGraphsUtils;
import org.apache.lucene.util.quantization.OptimizedScalarQuantizer;
import org.apache.lucene.util.quantization.QuantizedByteVectorValues.ScalarEncoding;
import org.apache.lucene.util.quantization.ScalarQuantizer;

/** The Lucene 10.6.1 side of knn_merge_parity.rs, which documents the cases and the output. */
public class KnnMergeParity {

  public static void main(String[] args) throws Exception {
    switch (args[0]) {
      case "write" -> {
        for (String name : args[2].split(",")) {
          write(Path.of(args[1]).resolve(name), new Case(name));
        }
      }
      case "read" -> {
        for (String name : args[2].split(",")) {
          read(Path.of(args[1]).resolve(name), new Case(name));
        }
      }
      case "graphs" -> graphs();
      case "quantizers" -> quantizers();
      default -> throw new IllegalArgumentException(args[0]);
    }
  }

  // ----- vectors -----

  static long hash(long doc, long i) {
    long z = doc * 1_000_003L + i + 0x9E3779B97F4A7C15L;
    z = (z ^ (z >>> 30)) * 0xBF58476D1CE4E5B9L;
    z = (z ^ (z >>> 27)) * 0x94D049BB133111EBL;
    return z ^ (z >>> 31);
  }

  static float[] vector(long doc, int dim, boolean unit) {
    float[] v = new float[dim];
    for (int i = 0; i < dim; i++) {
      v[i] = ((hash(doc, i) >>> 40) - (1 << 23)) / (float) (1 << 23);
    }
    if (unit) {
      double sum = 0;
      for (float x : v) {
        sum += (double) x * x;
      }
      double length = Math.sqrt(sum);
      for (int i = 0; i < dim; i++) {
        v[i] = (float) (v[i] / length);
      }
    } else {
      // away from the unit sphere: between 2 and 10
      float scale = 2 + (hash(doc, -1) >>> 40) / (float) (1 << 21);
      for (int i = 0; i < dim; i++) {
        v[i] *= scale;
      }
    }
    return v;
  }

  static byte[] bytes(long doc, int dim) {
    byte[] v = new byte[dim];
    for (int i = 0; i < dim; i++) {
      v[i] = (byte) (hash(doc, i) >>> 56);
    }
    return v;
  }

  // ----- indexes -----

  static class Case {
    final String kind;
    final VectorSimilarityFunction similarity;
    final String shape;
    final int dim;

    Case(String name) {
      String[] parts = name.split("-");
      kind = parts[0];
      similarity = VectorSimilarityFunction.valueOf(parts[1]);
      shape = parts[2];
      dim = kind.equals("byte") ? 7 : 13;
    }

    int[] segments() {
      return shape.equals("equal") ? new int[] {150, 150, 150} : new int[] {260, 340, 150};
    }

    KnnVectorsFormat format() {
      return switch (kind) {
        case "float", "byte" -> new Lucene99HnswVectorsFormat(8, 40, 0);
        default ->
            new Lucene104HnswScalarQuantizedVectorsFormat(
                ScalarEncoding.valueOf(kind), 8, 40, 1, null, 0);
      };
    }

    boolean hasVector(int doc) {
      return (shape.equals("sparse") || shape.equals("emptied")) == false || doc % 3 != 0;
    }

    /** {@code segment} and {@code i} place the document; {@code doc} is its id. */
    boolean deleted(int segment, int i, int doc) {
      return switch (shape) {
        case "deletes", "sorted" -> i % 4 == 1;
        case "overthreshold" -> segment == 1 && i % 5 < 3;
        case "decay" -> segment == 1 && i % 7 == 0;
        case "emptied" -> hasVector(doc);
        default -> false;
      };
    }

    Field field(int doc) {
      return kind.equals("byte")
          ? new KnnByteVectorField("v", bytes(doc, dim), similarity)
          : new KnnFloatVectorField("v", vector(doc, dim, unit()), similarity);
    }

    boolean unit() {
      return similarity == VectorSimilarityFunction.DOT_PRODUCT;
    }

    Query query(int q) {
      return kind.equals("byte")
          ? new KnnByteVectorQuery("v", bytes(1_000_000 + q, dim), 10)
          : new KnnFloatVectorQuery("v", vector(1_000_000 + q, dim, unit()), 10);
    }
  }

  static IndexWriterConfig config(Case c) {
    IndexWriterConfig config =
        new IndexWriterConfig()
            .setCodec(TestUtil.alwaysKnnVectorsFormat(c.format()))
            .setMergeScheduler(new SerialMergeScheduler())
            .setMergePolicy(NoMergePolicy.INSTANCE)
            .setUseCompoundFile(false);
    if (c.shape.equals("sorted")) {
      config.setIndexSort(new Sort(new SortField("sort", SortField.Type.LONG)));
    }
    return config;
  }

  static final InfoStream PRINT =
      new InfoStream() {
        @Override
        public void message(String component, String message) {
          print(message);
        }

        @Override
        public boolean isEnabled(String component) {
          return component.equals("HNSW");
        }

        @Override
        public void close() {}
      };

  static void write(Path out, Case c) throws Exception {
    System.out.println("case " + out.getFileName());
    Files.createDirectories(out);
    IndexWriterConfig config = config(c);
    config.setInfoStream(PRINT);
    try (FSDirectory dir = FSDirectory.open(out);
        IndexWriter w = new IndexWriter(dir, config)) {
      int doc = 0;
      int segment = 0;
      List<String> deletes = new ArrayList<>();
      for (int size : c.segments()) {
        for (int i = 0; i < size; i++, doc++) {
          Document d = new Document();
          d.add(new StringField("id", Integer.toString(doc), Field.Store.YES));
          d.add(new NumericDocValuesField("sort", hash(doc, -2) >>> 1));
          if (c.hasVector(doc)) {
            d.add(c.field(doc));
          }
          w.addDocument(d);
          if (c.deleted(segment, i, doc)) {
            deletes.add(Integer.toString(doc));
          }
        }
        w.commit();
        segment++;
      }
      dump(dir, "flushed", out);
      for (String id : deletes) {
        w.deleteDocuments(new Term("id", id));
      }
      w.commit();
      w.getConfig().setMergePolicy(new TieredMergePolicy());
      w.forceMerge(1);
      w.commit();
      dump(dir, "merged", out);
    }
  }

  /** Prints an {@code HNSW} message without the time it reports. */
  static void print(String message) {
    System.out.println("hnsw " + message.replaceAll("[0-9.]+ ms", "T ms").trim());
  }

  static void dump(Directory dir, String stage, Path out) throws Exception {
    for (SegmentCommitInfo info : SegmentInfos.readLatestCommit(dir)) {
      System.out.println(
          "segment "
              + stage
              + " "
              + info.info.name
              + " "
              + HexFormat.of().formatHex(info.info.getId()));
      for (String file : new TreeSet<>(info.files())) {
        if (file.matches(".*\\.v[a-z]+")) {
          byte[] bytes = Files.readAllBytes(out.resolve(file));
          System.out.println("file " + file + " " + HexFormat.of().formatHex(bytes));
        }
      }
    }
  }

  static void read(Path in, Case c) throws Exception {
    System.out.println("case " + in.getFileName());
    try (FSDirectory dir = FSDirectory.open(in)) {
      try (CheckIndex check = new CheckIndex(dir)) {
        check.setLevel(CheckIndex.Level.MIN_LEVEL_FOR_SLOW_CHECKS);
        System.out.println("clean " + check.checkIndex().clean);
      }
      try (DirectoryReader reader = DirectoryReader.open(dir)) {
        LeafReader leaf = reader.leaves().get(0).reader();
        boolean isByte = c.kind.equals("byte");
        KnnVectorValues values =
            isByte ? leaf.getByteVectorValues("v") : leaf.getFloatVectorValues("v");
        KnnVectorValues.DocIndexIterator it = values.iterator();
        while (it.nextDoc() != KnnVectorValues.DocIndexIterator.NO_MORE_DOCS) {
          int hash =
              isByte
                  ? Arrays.hashCode(((ByteVectorValues) values).vectorValue(it.index()))
                  : Arrays.hashCode(((FloatVectorValues) values).vectorValue(it.index()));
          System.out.println(
              "vector "
                  + it.docID()
                  + " "
                  + it.index()
                  + " "
                  + leaf.storedFields().document(it.docID()).get("id")
                  + " "
                  + hash);
        }
        IndexSearcher searcher = new IndexSearcher(reader);
        for (int q = 0; q < 5; q++) {
          for (ScoreDoc hit : searcher.search(c.query(q), 10).scoreDocs) {
            System.out.println(
                "hit " + q + " " + hit.doc + " " + Integer.toHexString(bits(hit.score)));
          }
        }
      }
    }
  }

  static int bits(float f) {
    return Float.floatToIntBits(f);
  }

  // ----- graphs -----

  static void graphs() throws Exception {
    HnswGraphBuilder.randSeed = 42;
    for (int m : new int[] {16, 10}) {
      for (VectorSimilarityFunction similarity :
          new VectorSimilarityFunction[] {
            VectorSimilarityFunction.EUCLIDEAN, VectorSimilarityFunction.MAXIMUM_INNER_PRODUCT
          }) {
        for (String deletes : new String[] {"none", "sparse", "dense", "upper"}) {
          int size = 600;
          int dim = 9;
          List<float[]> vectors = new ArrayList<>();
          for (int i = 0; i < size; i++) {
            vectors.add(vector(i, dim, false));
          }
          RandomVectorScorerSupplier supplier =
              DefaultFlatVectorScorer.INSTANCE.getRandomVectorScorerSupplier(
                  similarity, FloatVectorValues.fromFloats(vectors, dim));
          OnHeapHnswGraph graph = HnswGraphBuilder.create(supplier, m, 50, 42).build(size);
          int entry = graph.entryNode();
          int[] map = new int[size];
          int live = 0;
          for (int i = 0; i < size; i++) {
            boolean deleted =
                switch (deletes) {
                  case "sparse" -> i % 9 == 4;
                  case "dense" -> i % 5 < 3;
                  // empties the upper levels, which the rebalance fills again
                  case "upper" -> graph.nodeExistAtLevel(1, i) && i != entry;
                  default -> false;
                };
            map[i] = deleted ? -1 : live++;
          }
          System.out.println("graph " + m + " " + similarity + " " + deletes);
          dump(InitializedHnswGraphBuilder.initGraph(graph, map, live, 50, supplier), live);
          if (deletes.equals("sparse")) {
            // the nodes the deletes took are inserted again, after the others
            FixedBitSet initialized = new FixedBitSet(size);
            for (int i = 0; i < size; i++) {
              if (map[i] != -1) {
                map[i] = i;
                initialized.set(i);
              }
            }
            InitializedHnswGraphBuilder grown =
                InitializedHnswGraphBuilder.fromGraph(
                    supplier, 50, 42, graph, map, initialized, size);
            grown.setInfoStream(PRINT);
            System.out.println("graph grown");
            dump(grown.build(size), size);
          }
        }
      }
    }
    for (int workers : new int[] {0, -1}) {
      List<float[]> vectors = List.of(vector(0, 4, false), vector(1, 4, false));
      RandomVectorScorerSupplier supplier =
          DefaultFlatVectorScorer.INSTANCE.getRandomVectorScorerSupplier(
              VectorSimilarityFunction.EUCLIDEAN, FloatVectorValues.fromFloats(vectors, 4));
      OnHeapHnswGraph graph = HnswGraphBuilder.create(supplier, 16, 50, 42).build(2);
      try {
        new HnswConcurrentMergeBuilder(
                new TaskExecutor(Runnable::run), workers, supplier, 16, 50, graph, null)
            .build(2);
        System.out.println("workers " + workers + " built");
      } catch (RuntimeException e) {
        System.out.println("workers " + workers + " " + e.getClass().getName());
      }
    }
    for (int max : new int[] {2, 9, 13, 33}) {
      TableGraph graph = new TableGraph(200, max);
      int[] joined = new int[graph.size()];
      int count = 0;
      IntHashSet set = UpdateGraphsUtils.computeJoinSet(graph);
      for (IntCursor cursor : set) {
        joined[count++] = cursor.value;
      }
      joined = Arrays.copyOf(joined, count);
      Arrays.sort(joined);
      System.out.println("join " + max + " " + Arrays.toString(joined));
    }
  }

  static void dump(OnHeapHnswGraph graph, int nodes) throws Exception {
    System.out.println(
        "size " + graph.size() + " levels " + graph.numLevels() + " entry " + graph.entryNode());
    for (int level = 0; level < graph.numLevels(); level++) {
      for (int node = 0; node < nodes; node++) {
        if (graph.nodeExistAtLevel(level, node) == false) {
          continue;
        }
        NeighborArray neighbors = graph.getNeighbors(level, node);
        StringBuilder line = new StringBuilder("node " + level + " " + node + ":");
        for (int i = 0; i < neighbors.size(); i++) {
          line.append(' ').append(neighbors.nodes()[i]).append('/');
          line.append(Integer.toHexString(bits(neighbors.getScores(i))));
        }
        System.out.println(line);
      }
    }
  }

  /** A one-level graph whose nodes have between 0 and {@code max} distinct neighbours. */
  static class TableGraph extends HnswGraph {
    final int[][] neighbors;
    int node;
    int next;

    TableGraph(int size, int max) {
      neighbors = new int[size][];
      for (int i = 0; i < size; i++) {
        int degree = (int) ((hash(i, max) >>> 1) % (max + 1));
        neighbors[i] = new int[degree];
        int first = (int) ((hash(i, -max) >>> 1) % size);
        for (int j = 0; j < degree; j++) {
          neighbors[i][j] = (first + 3 * j) % size;
        }
      }
    }

    @Override
    public void seek(int level, int target) {
      node = target;
      next = 0;
    }

    @Override
    public int size() {
      return neighbors.length;
    }

    @Override
    public int nextNeighbor() {
      return next < neighbors[node].length ? neighbors[node][next++] : Integer.MAX_VALUE;
    }

    @Override
    public int numLevels() {
      return 1;
    }

    @Override
    public int maxConn() {
      return 16;
    }

    @Override
    public int entryNode() {
      return 0;
    }

    @Override
    public int neighborCount() {
      return neighbors[node].length;
    }

    @Override
    public NodesIterator getNodesOnLevel(int level) {
      return new DenseNodesIterator(size());
    }
  }

  // ----- quantizers -----

  static void quantizers() throws Exception {
    float negativeNaN = Float.intBitsToFloat(0xFFC00000);
    float[][] vectors = {
      {1f, negativeNaN, -2f, 0.5f},
      {-0f, 0f, -0f, 0f},
      {0f, -0f, 0f, -0f},
      {-0f, 3f, -0f, -1f},
      {negativeNaN, negativeNaN, Float.NaN, negativeNaN},
      {Float.NaN, 1f, 2f, 3f},
      {Float.POSITIVE_INFINITY, 1f, -0f, negativeNaN},
      {Float.NEGATIVE_INFINITY, 1f, 2f, 0f},
      {5f, 5f, 5f, 5f},
    };
    float[][] centroids = {{0f, 0f, 0f, 0f}, {-0f, -0f, 1f, 0.5f}, {0f, negativeNaN, 0f, 0f}};
    VectorSimilarityFunction[] similarities = {
      VectorSimilarityFunction.EUCLIDEAN,
      VectorSimilarityFunction.DOT_PRODUCT,
      VectorSimilarityFunction.MAXIMUM_INNER_PRODUCT
    };
    for (VectorSimilarityFunction similarity : similarities) {
      OptimizedScalarQuantizer osq = new OptimizedScalarQuantizer(similarity);
      for (float[] centroid : centroids) {
        for (float[] vector : vectors) {
          for (byte bits : new byte[] {1, 2, 4, 7, 8}) {
            byte[] dest = new byte[4];
            print("single", osq.scalarQuantize(vector.clone(), dest, bits, centroid), dest);
          }
          byte[][] dests = new byte[2][4];
          OptimizedScalarQuantizer.QuantizationResult[] results =
              osq.multiScalarQuantize(vector.clone(), dests, new byte[] {1, 4}, centroid);
          print("multi", results[0], dests[0]);
          print("multi", results[1], dests[1]);
        }
      }
    }
    for (byte bits : new byte[] {4, 7}) {
      for (float[] vector : vectors) {
        ScalarQuantizer quantizer;
        try {
          quantizer =
              ScalarQuantizer.fromVectors(
                  FloatVectorValues.fromFloats(List.of(vector, vectors[3]), 4), 1f, 2, bits);
        } catch (IllegalStateException e) {
          System.out.println("quantiles " + e.getMessage());
          continue;
        }
        StringBuilder line = new StringBuilder("quantiles ");
        line.append(Integer.toHexString(bits(quantizer.getLowerQuantile()))).append(' ');
        line.append(Integer.toHexString(bits(quantizer.getUpperQuantile())));
        for (float[] other : vectors) {
          byte[] dest = new byte[4];
          float offset =
              quantizer.quantize(other, dest, VectorSimilarityFunction.MAXIMUM_INNER_PRODUCT);
          line.append(' ').append(HexFormat.of().formatHex(dest)).append('/');
          line.append(Integer.toHexString(bits(offset)));
        }
        System.out.println(line);
      }
    }
  }

  static void print(String kind, OptimizedScalarQuantizer.QuantizationResult r, byte[] dest) {
    System.out.println(
        kind
            + " "
            + HexFormat.of().formatHex(dest)
            + " "
            + Integer.toHexString(bits(r.lowerInterval()))
            + " "
            + Integer.toHexString(bits(r.upperInterval()))
            + " "
            + Integer.toHexString(bits(r.additionalCorrection()))
            + " "
            + r.quantizedComponentSum());
  }
}
