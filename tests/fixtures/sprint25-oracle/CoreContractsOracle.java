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
import java.io.InputStream;
import java.io.PrintStream;
import java.lang.reflect.Constructor;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.Callable;
import org.apache.lucene.codecs.Codec;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.FieldType;
import org.apache.lucene.document.LateInteractionField;
import org.apache.lucene.document.NumericDocValuesField;
import org.apache.lucene.document.StoredField;
import org.apache.lucene.document.StringField;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.FilterMergePolicy;
import org.apache.lucene.index.IndexFileNames;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.LeafReaderContext;
import org.apache.lucene.index.MergePolicy;
import org.apache.lucene.index.MergeScheduler;
import org.apache.lucene.index.MergeTrigger;
import org.apache.lucene.index.NoMergePolicy;
import org.apache.lucene.index.SegmentInfos;
import org.apache.lucene.index.SerialMergeScheduler;
import org.apache.lucene.index.Term;
import org.apache.lucene.index.VectorSimilarityFunction;
import org.apache.lucene.search.BlendedTermQuery;
import org.apache.lucene.search.CollectionTerminatedException;
import org.apache.lucene.search.CollectorManager;
import org.apache.lucene.search.DoubleValuesSource;
import org.apache.lucene.search.DoubleValuesSourceRescorer;
import org.apache.lucene.search.Explanation;
import org.apache.lucene.search.IndexSearcher;
import org.apache.lucene.search.LateInteractionRescorer;
import org.apache.lucene.search.LongValuesSource;
import org.apache.lucene.search.MatchAllDocsQuery;
import org.apache.lucene.search.Query;
import org.apache.lucene.search.QueryRescorer;
import org.apache.lucene.search.Rescorer;
import org.apache.lucene.search.ScoreMode;
import org.apache.lucene.search.SearcherLifetimeManager;
import org.apache.lucene.search.SimpleCollector;
import org.apache.lucene.search.Sort;
import org.apache.lucene.search.SortField;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FSDirectory;
import org.apache.lucene.store.FilterDirectory;
import org.apache.lucene.store.IOContext;
import org.apache.lucene.store.IndexInput;
import org.apache.lucene.store.IndexOutput;
import org.apache.lucene.store.MMapDirectory;
import org.apache.lucene.store.NIOFSDirectory;
import org.apache.lucene.util.ClasspathResourceLoader;
import org.apache.lucene.util.ResourceLoader;

/**
 * Small contracts of Lucene Core. The Rust side is {@code tests/core_contracts.rs}, which prints
 * the same lines.
 *
 * <p>Usage: {@code CoreContractsOracle directory <empty folder> | sorting | resources | explain |
 * leaf | lifetime | merged | blended}.
 */
public class CoreContractsOracle {

  private static final PrintStream OUT = new PrintStream(System.out, true, StandardCharsets.UTF_8);

  public static void main(String[] args) throws Exception {
    switch (args[0]) {
      case "directory" -> directory(Path.of(args[1]));
      case "sorting" -> sorting();
      case "resources" -> resources();
      case "explain" -> explain();
      case "leaf" -> leaf();
      case "lifetime" -> lifetime();
      case "merged" -> merged();
      case "blended" -> blended();
      default -> throw new IllegalArgumentException(args[0]);
    }
  }

  /** Every method of a closed {@link FSDirectory}. */
  private static void directory(Path root) throws IOException {
    for (String name : List.of("nio", "mmap")) {
      Path path = Files.createDirectory(root.resolve(name)).toRealPath();
      FSDirectory dir = name.equals("nio") ? new NIOFSDirectory(path) : new MMapDirectory(path);
      try (IndexOutput out = dir.createOutput("a", IOContext.DEFAULT)) {
        out.writeInt(1);
      }
      dir.close();
      call(path, name + " listAll", () -> List.of(dir.listAll()));
      call(path, name + " fileLength", () -> dir.fileLength("a"));
      call(path, name + " createOutput", () -> dir.createOutput("b", IOContext.DEFAULT) != null);
      call(
          path,
          name + " createTempOutput",
          () -> dir.createTempOutput("c", "d", IOContext.DEFAULT) != null);
      call(
          path,
          name + " sync",
          () -> {
            dir.sync(List.of("a"));
            return "done";
          });
      call(
          path,
          name + " syncMetaData",
          () -> {
            dir.syncMetaData();
            return "done";
          });
      call(
          path,
          name + " rename",
          () -> {
            dir.rename("a", "z");
            return "done";
          });
      call(path, name + " openInput", () -> dir.openInput("a", IOContext.DEFAULT) != null);
      call(path, name + " obtainLock", () -> dir.obtainLock("l") != null);
      call(path, name + " getPendingDeletions", dir::getPendingDeletions);
      for (int i = 0; i < 2; i++) {
        call(
            path,
            name + " deleteFile",
            () -> {
              dir.deleteFile("a");
              return "done";
            });
      }
      call(
          path,
          name + " close",
          () -> {
            dir.close();
            return "done";
          });
      OUT.println(name + " a exists " + Files.exists(path.resolve("a")));
    }
  }

  private static void call(Path path, String label, Callable<Object> body) {
    String outcome;
    try {
      outcome = body.call().toString();
    } catch (Exception e) {
      outcome = e.toString();
    }
    OUT.println(label + ": " + outcome.replace(path.toString(), "<dir>"));
  }

  /** Fails to open some temporary files, and logs the deletion of all of them. */
  private static final class FailingDirectory extends FilterDirectory {
    private final String failing;
    private final List<String> log = Collections.synchronizedList(new ArrayList<>());

    FailingDirectory(String failing) {
      super(new ByteBuffersDirectory());
      this.failing = failing;
    }

    @Override
    public IndexInput openInput(String name, IOContext context) throws IOException {
      if (name.contains(failing) && name.endsWith(".tmp")) {
        log.add("open " + name);
        throw new IOException("cannot open " + name);
      }
      return super.openInput(name, context);
    }

    @Override
    public void deleteFile(String name) throws IOException {
      if (name.endsWith(".tmp")) {
        log.add("delete " + name);
      }
      super.deleteFile(name);
    }
  }

  /** The temporary files of a sorted flush whose reader does not open. */
  private static void sorting() throws IOException {
    FieldType vectors = new FieldType(StringField.TYPE_NOT_STORED);
    vectors.setStoreTermVectors(true);
    vectors.freeze();
    for (String failing : List.of(".fdt", ".tvd")) {
      FailingDirectory dir = new FailingDirectory(failing);
      IndexWriterConfig config = new IndexWriterConfig();
      config.setIndexSort(new Sort(new SortField("sort", SortField.Type.LONG)));
      config.setMergeScheduler(new SerialMergeScheduler());
      IndexWriter writer = new IndexWriter(dir, config);
      for (int i = 0; i < 3; i++) {
        Document doc = new Document();
        doc.add(new NumericDocValuesField("sort", 3 - i));
        doc.add(new StoredField("stored", "value " + i));
        doc.add(new Field("vectors", "word" + i, vectors));
        writer.addDocument(doc);
      }
      try {
        writer.commit();
        OUT.println(failing + " commit: done");
      } catch (IOException e) {
        OUT.println(failing + " commit: " + e);
      }
      writer.rollback();
      // The temporary files are the values of a HashMap.
      List<String> log = new ArrayList<>(dir.log);
      Collections.sort(log);
      for (String line : log) {
        OUT.println(failing + " " + line);
      }
      OUT.println(failing + " files " + Arrays.toString(dir.listAll()));
    }
  }

  /** The names a {@link ClasspathResourceLoader} finds. */
  private static void resources() {
    String service = "META-INF/services/org.apache.lucene.codecs.Codec";
    String type = "org/apache/lucene/codecs/Codec.class";
    List<String> names =
        List.of(
            service, "/" + service, "//" + service, type, "/" + type, "Codec.class", "/Codec.class");
    resources("class", new ClasspathResourceLoader(Codec.class), names);
    resources("loader", new ClasspathResourceLoader(Codec.class.getClassLoader()), names);
  }

  private static void resources(String label, ResourceLoader loader, List<String> names) {
    for (String name : names) {
      try (InputStream in = loader.openResource(name)) {
        OUT.println(label + " " + name + ": " + (in != null));
      } catch (IOException e) {
        OUT.println(label + " " + name + ": " + e);
      }
    }
  }

  private static final class Combine extends DoubleValuesSourceRescorer {
    Combine(DoubleValuesSource source) {
      super(source);
    }

    @Override
    protected float combine(float firstPassScore, boolean valuePresent, double sourceValue) {
      return valuePresent ? (float) sourceValue : firstPassScore;
    }
  }

  /** The class {@link QueryRescorer#rescore} instantiates, which it does not hand out. */
  private static Rescorer linearCombination(Query query) throws ReflectiveOperationException {
    Constructor<?> constructor =
        Class.forName("org.apache.lucene.search.QueryRescorer$1")
            .getDeclaredConstructor(Query.class, double.class);
    constructor.setAccessible(true);
    return (Rescorer) constructor.newInstance(query, 2d);
  }

  private static final class Sum extends QueryRescorer {
    Sum(Query query) {
      super(query);
    }

    @Override
    protected float combine(
        float firstPassScore, boolean secondPassMatches, float secondPassScore) {
      return firstPassScore + secondPassScore;
    }
  }

  /** The text of {@link Rescorer#explain}. */
  private static void explain() throws IOException, ReflectiveOperationException {
    try (Directory dir = new ByteBuffersDirectory()) {
      try (IndexWriter writer = new IndexWriter(dir, new IndexWriterConfig())) {
        Document doc = new Document();
        doc.add(new NumericDocValuesField("n", 7));
        doc.add(new LateInteractionField("late", new float[][] {{1, 0}}));
        writer.addDocument(doc);
      }
      try (DirectoryReader reader = DirectoryReader.open(dir)) {
        IndexSearcher searcher = new IndexSearcher(reader);
        float[][] query = {{1, 0}};
        List<Rescorer> rescorers =
            List.of(
                new Combine(DoubleValuesSource.fromLongField("n")),
                new Combine(DoubleValuesSource.constant(2)),
                new Combine(DoubleValuesSource.fromQuery(new MatchAllDocsQuery())),
                new Combine(LongValuesSource.constant(3).toDoubleValuesSource()),
                LateInteractionRescorer.create("late", query),
                LateInteractionRescorer.withFallbackToFirstPassScore(
                    "late", query, VectorSimilarityFunction.DOT_PRODUCT),
                linearCombination(new MatchAllDocsQuery()),
                new Sum(new MatchAllDocsQuery()));
        for (Rescorer rescorer : rescorers) {
          OUT.println(
              rescorer
                  .explain(searcher, Explanation.match(1.5f, "first"), 0)
                  .getDescription());
        }
      }
    }
  }

  /** A {@link SimpleCollector} that ends the second leaf in {@code doSetNextReader}. */
  private static void leaf() throws IOException {
    try (Directory dir = new ByteBuffersDirectory()) {
      IndexWriterConfig config = new IndexWriterConfig().setMergePolicy(NoMergePolicy.INSTANCE);
      try (IndexWriter writer = new IndexWriter(dir, config)) {
        for (int i = 0; i < 6; i++) {
          writer.addDocument(new Document());
          if (i % 2 == 1) {
            writer.commit();
          }
        }
      }
      try (DirectoryReader reader = DirectoryReader.open(dir)) {
        IndexSearcher searcher = new IndexSearcher(reader);
        CollectorManager<SkipSecondLeaf, List<Integer>> manager =
            new CollectorManager<>() {
              @Override
              public SkipSecondLeaf newCollector() {
                return new SkipSecondLeaf();
              }

              @Override
              public List<Integer> reduce(Collection<SkipSecondLeaf> collectors) {
                List<Integer> docs = new ArrayList<>();
                collectors.forEach(collector -> docs.addAll(collector.docs));
                return docs;
              }
            };
        OUT.println(searcher.search(new MatchAllDocsQuery(), manager));
      }
    }
  }

  private static final class SkipSecondLeaf extends SimpleCollector {
    private final List<Integer> docs = new ArrayList<>();
    private int docBase;

    @Override
    protected void doSetNextReader(LeafReaderContext context) {
      if (context.ord == 1) {
        throw new CollectionTerminatedException();
      }
      docBase = context.docBase;
    }

    @Override
    public void collect(int doc) {
      docs.add(docBase + doc);
    }

    @Override
    public ScoreMode scoreMode() {
      return ScoreMode.COMPLETE_NO_SCORES;
    }
  }

  /** The order in which {@link SearcherLifetimeManager#close} closes the searchers. */
  private static void lifetime() throws IOException {
    try (Directory dir = new ByteBuffersDirectory();
        IndexWriter writer = new IndexWriter(dir, new IndexWriterConfig())) {
      SearcherLifetimeManager manager = new SearcherLifetimeManager();
      for (int i = 0; i < 12; i++) {
        writer.addDocument(new Document());
        writer.commit();
        DirectoryReader reader = DirectoryReader.open(dir);
        long version = manager.record(new IndexSearcher(reader));
        OUT.println("record " + version);
        reader.getReaderCacheHelper().addClosedListener(key -> OUT.println("close " + version));
        reader.close();
      }
      manager.close();
    }
  }

  /** The merges a {@code getReader} waits for: the first 26 segments, two by two. */
  private static final class Pairs extends FilterMergePolicy {
    Pairs() {
      super(NoMergePolicy.INSTANCE);
    }

    @Override
    public MergeSpecification findFullFlushMerges(
        MergeTrigger trigger, SegmentInfos infos, MergeContext context) {
      if (trigger != MergeTrigger.GET_READER) {
        return null;
      }
      MergeSpecification merges = new MergeSpecification();
      for (int i = 0; i < infos.size(); i += 2) {
        merges.add(new OneMerge(List.of(infos.info(i), infos.info(i + 1))));
      }
      return merges;
    }
  }

  /**
   * Runs the merges a {@code getReader} waits for, then deletes every segment and fails: only the
   * merged readers hold the files of the merged segments.
   */
  private static final class FailingScheduler extends MergeScheduler {
    private IndexWriter writer;

    @Override
    public void merge(MergeSource source, MergeTrigger trigger) throws IOException {
      for (MergePolicy.OneMerge merge = source.getNextMerge();
          merge != null;
          merge = source.getNextMerge()) {
        source.merge(merge);
      }
      if (trigger == MergeTrigger.GET_READER) {
        writer.deleteAll();
        throw new IOException("no reader");
      }
    }

    @Override
    public void close() {}
  }

  /** The order in which a {@code getReader} that fails closes the readers of merged segments. */
  private static void merged() throws IOException {
    int segments = 26;
    List<String> deleted = new ArrayList<>();
    Directory dir =
        new FilterDirectory(new ByteBuffersDirectory()) {
          @Override
          public void deleteFile(String name) throws IOException {
            // One file of each segment: they are deleted in the order of a set.
            if (name.endsWith(".si")) {
              String segment = IndexFileNames.parseSegmentName(name);
              if (Integer.parseInt(segment.substring(1), Character.MAX_RADIX) >= segments) {
                deleted.add(segment);
              }
            }
            super.deleteFile(name);
          }
        };
    FailingScheduler scheduler = new FailingScheduler();
    IndexWriter writer =
        new IndexWriter(
            dir,
            new IndexWriterConfig()
                .setMergePolicy(new Pairs())
                .setMergeScheduler(scheduler)
                .setMaxFullFlushMergeWaitMillis(60_000));
    scheduler.writer = writer;
    for (int i = 0; i < segments; i++) {
      writer.addDocument(new Document());
      writer.flush();
    }
    try {
      DirectoryReader.open(writer).close();
      OUT.println("open: done");
    } catch (IOException e) {
      OUT.println("open: " + e);
    }
    OUT.println(deleted);
    writer.close();
  }

  /** The text and the rewritten form of a {@link BlendedTermQuery} with one boosted term. */
  private static void blended() throws IOException {
    Directory dir = new ByteBuffersDirectory();
    try (IndexWriter writer = new IndexWriter(dir, new IndexWriterConfig())) {
      Document document = new Document();
      document.add(new StringField("f", "a", Field.Store.NO));
      writer.addDocument(document);
    }
    float[] boosts = {1, 2, Float.NaN, Float.POSITIVE_INFINITY, Float.NEGATIVE_INFINITY, -1, -0f, 0};
    try (DirectoryReader reader = DirectoryReader.open(dir)) {
      IndexSearcher searcher = new IndexSearcher(reader);
      for (float boost : boosts) {
        BlendedTermQuery query =
            new BlendedTermQuery.Builder()
                .add(new Term("f", "a"), boost)
                .add(new Term("f", "b"))
                .build();
        call(Path.of("<none>"), boost + " text", () -> query.toString("f"));
        call(Path.of("<none>"), boost + " rewrite", () -> query.rewrite(searcher).toString("f"));
      }
    }
  }
}
