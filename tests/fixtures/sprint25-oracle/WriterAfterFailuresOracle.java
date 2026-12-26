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

import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.PrintStream;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import org.apache.lucene.analysis.TokenStream;
import org.apache.lucene.analysis.tokenattributes.CharTermAttribute;
import org.apache.lucene.analysis.tokenattributes.PayloadAttribute;
import org.apache.lucene.analysis.tokenattributes.TermToBytesRefAttribute;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.FieldType;
import org.apache.lucene.document.KnnFloatVectorField;
import org.apache.lucene.document.LongPoint;
import org.apache.lucene.document.NumericDocValuesField;
import org.apache.lucene.document.StoredField;
import org.apache.lucene.document.StoredValue;
import org.apache.lucene.document.StringField;
import org.apache.lucene.document.TextField;
import org.apache.lucene.document.column.Column;
import org.apache.lucene.document.column.ColumnBatch;
import org.apache.lucene.document.column.DictionaryColumn;
import org.apache.lucene.document.column.OrdinalsCursor;
import org.apache.lucene.document.column.OrdinalsTupleCursor;
import org.apache.lucene.index.CheckIndex;
import org.apache.lucene.index.CodecReader;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.DocValuesType;
import org.apache.lucene.index.FieldInvertState;
import org.apache.lucene.index.FilterMergePolicy;
import org.apache.lucene.index.IndexOptions;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.LeafReaderContext;
import org.apache.lucene.index.LogDocMergePolicy;
import org.apache.lucene.index.MergePolicy;
import org.apache.lucene.index.MergeTrigger;
import org.apache.lucene.index.NoMergePolicy;
import org.apache.lucene.index.SegmentCommitInfo;
import org.apache.lucene.index.SegmentInfos;
import org.apache.lucene.index.SerialMergeScheduler;
import org.apache.lucene.index.StoredFieldDataInput;
import org.apache.lucene.index.Term;
import org.apache.lucene.search.CollectionStatistics;
import org.apache.lucene.search.DocIdSetIterator;
import org.apache.lucene.search.Sort;
import org.apache.lucene.search.SortField;
import org.apache.lucene.search.TermQuery;
import org.apache.lucene.search.TermStatistics;
import org.apache.lucene.search.similarities.BM25Similarity;
import org.apache.lucene.search.similarities.Similarity;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.DataInput;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FilterDirectory;
import org.apache.lucene.store.IOContext;
import org.apache.lucene.store.IndexInput;
import org.apache.lucene.store.IndexOutput;
import org.apache.lucene.util.AttributeImpl;
import org.apache.lucene.util.AttributeReflector;
import org.apache.lucene.util.BytesRef;
import org.apache.lucene.util.IOSupplier;
import org.apache.lucene.util.InfoStream;

/**
 * What an {@code IndexWriter} does after one of its callbacks threw an unchecked exception (rmp
 * #878, #879). The Rust side is {@code tests/writer_after_panics.rs}, which prints the same lines.
 *
 * <p>Each pair of arguments names a point, {@code source|text}, and how the scenario ends, {@code
 * close} or {@code rollback}, or {@code open} for one that throws in the constructor of the writer.
 * {@code fields} ends as {@code close} does and gives the documents a field of every kind the
 * indexing chain writes; {@code sorted} does the same in an index with an index sort. The point
 * throws once, a {@code RuntimeException} in one scenario and an {@code AssertionError} in another;
 * the writer then goes on being used, and the lines report how every operation ended and what is
 * left of the writer and of its directory.
 */
public class WriterAfterFailuresOracle {
  private static final PrintStream OUT =
      new PrintStream(new FileOutputStream(FileDescriptor.out), true);

  /** The components of the info stream; {@code TP} is the one of the test points. */
  private static final List<String> COMPONENTS = List.of("BD", "DW", "DWPT", "IFD", "IW", "TP");

  public static void main(String[] args) throws Exception {
    for (int i = 0; i < args.length; i += 2) {
      for (boolean error : new boolean[] {false, true}) {
        run(args[i], args[i + 1], error);
      }
    }
    // A scenario that hangs leaves its thread behind.
    System.exit(0);
  }

  private static void run(String point, String end, boolean error) throws Exception {
    Log log = new Log();
    log.line("scenario " + point + (error ? " error " : " exception ") + end);
    Thread thread =
        new Thread(
            () -> {
              try {
                if (end.equals("open")) {
                  opening(log, point, error);
                } else {
                  scenario(log, point, end, error);
                }
              } catch (Throwable t) {
                log.line("scenario threw " + t);
              }
            });
    thread.setDaemon(true);
    thread.start();
    thread.join(20_000);
    if (thread.isAlive()) {
      log.line("hangs");
    }
    synchronized (log) {
      log.lines.forEach(OUT::println);
    }
  }

  // -------------------------------------------------------------------------
  // The scenario
  // -------------------------------------------------------------------------

  private static void scenario(Log log, String point, String end, boolean error) throws Exception {
    boolean rollback = end.equals("rollback");
    boolean sorted = end.equals("sorted");
    Directory other = other();
    Faults faults = new Faults(error, sorted || end.equals("fields"), sorted);
    Directory memory = new ByteBuffersDirectory();
    Directory dir = new FaultyDirectory(memory, faults);
    IndexWriter writer = new TestPointsWriter(dir, config(faults));
    for (int id = 0; id < 4; id++) {
      writer.addDocument(document(faults, id));
      if (id % 2 == 1) {
        writer.commit();
      }
    }

    faults.arm(point);
    log.attempt("add", () -> writer.addDocument(document(faults, 10)));
    log.attempt("batch", () -> writer.addDocuments(documents(faults, 11, 14)));
    log.attempt("columns", () -> writer.addBatch(new FaultyColumns(faults)));
    log.attempt("update", () -> writer.updateDocument(id(10), document(faults, 10)));
    log.attempt("delete", () -> writer.deleteDocuments(id(1), id(11)));
    log.attempt("deleteQuery", () -> writer.deleteDocuments(new TermQuery(id(12))));
    log.attempt("updateValue", () -> writer.updateNumericDocValue(id(2), "price", 20));
    log.attempt("flush", writer::flush);
    log.attempt("updateValue", () -> writer.updateNumericDocValue(id(13), "price", 130));
    log.attempt("add", () -> writer.addDocument(document(faults, 15)));
    log.attempt("flush", writer::flush);
    log.attempt("delete", () -> writer.deleteDocuments(id(15)));
    log.attempt("reader", () -> reopen(writer));
    log.attempt("add", () -> writer.addDocument(document(faults, 16)));
    log.attempt("reader", () -> reopen(writer));
    log.attempt("commit", writer::commit);
    if (rollback == false) {
      log.attempt("add", () -> writer.addDocument(document(faults, 20)));
      log.attempt("flushNextBuffer", writer::flushNextBuffer);
      log.attempt("forceMerge", () -> writer.forceMerge(1));
      log.attempt("addIndexes", () -> writer.addIndexes(other));
      log.attempt("addReaders", () -> addReaders(writer, other));
      log.attempt("add", () -> writer.addDocument(document(faults, 21)));
      log.attempt("prepareCommit", writer::prepareCommit);
      log.attempt("commit", writer::commit);
      log.attempt("add", () -> writer.addDocument(document(faults, 22)));
      log.attempt("deleteAll", writer::deleteAll);
      log.attempt("deleteUnusedFiles", writer::deleteUnusedFiles);
    }
    log.attempt("add", () -> writer.addDocument(document(faults, 30)));
    log.attempt("update", () -> writer.updateDocument(id(0), document(faults, 31)));
    log.line("open " + writer.isOpen() + ", tragedy " + describe(writer.getTragicException()));
    if (rollback) {
      log.attempt("rollback", writer::rollback);
    } else {
      log.attempt("close", writer::close);
    }
    log.line(
        "reached "
            + (faults.point == null)
            + ", open "
            + writer.isOpen()
            + ", tragedy "
            + describe(writer.getTragicException()));
    left(log, dir, memory);
  }

  /** The constructor of the writer throws; another writer is then opened. */
  private static void opening(Log log, String point, boolean error) throws Exception {
    Faults faults = new Faults(error, false, false);
    Directory memory = new ByteBuffersDirectory();
    Directory dir = new FaultyDirectory(memory, faults);
    try (IndexWriter writer = new TestPointsWriter(dir, config(faults))) {
      writer.addDocument(document(faults, 0));
    }
    faults.arm(point);
    log.attempt("open", () -> new TestPointsWriter(dir, config(faults)).close());
    log.line("reached " + (faults.point == null));
    left(log, dir, memory);
    log.attempt(
        "reopen",
        () -> {
          try (IndexWriter writer = new TestPointsWriter(dir, config(faults))) {
            writer.addDocument(document(faults, 1));
          }
        });
    left(log, dir, memory);
  }

  /** What is left of the directory. */
  private static void left(Log log, Directory dir, Directory memory) throws IOException {
    String lock = "free";
    try {
      dir.obtainLock(IndexWriter.WRITE_LOCK_NAME).close();
    } catch (IOException _) {
      lock = "held";
    }
    log.line("write lock " + lock);
    log.line("files " + String.join(" ", memory.listAll()));
    log.attempt(
        "count",
        () -> {
          try (DirectoryReader reader = DirectoryReader.open(memory)) {
            log.line("docs " + reader.numDocs() + " of " + reader.maxDoc());
          }
        });
    if (lock.equals("held")) {
      // CheckIndex takes the lock too.
      return;
    }
    log.attempt(
        "check",
        () -> {
          try (CheckIndex check = new CheckIndex(memory)) {
            log.line("clean " + check.checkIndex().clean);
          }
        });
  }

  private static void reopen(IndexWriter writer) throws IOException {
    try (DirectoryReader reader = DirectoryReader.open(writer)) {
      reader.numDocs();
    }
  }

  private static void addReaders(IndexWriter writer, Directory other) throws IOException {
    try (DirectoryReader reader = DirectoryReader.open(other)) {
      List<CodecReader> leaves = new ArrayList<>();
      for (LeafReaderContext leaf : reader.leaves()) {
        leaves.add((CodecReader) leaf.reader());
      }
      writer.addIndexes(leaves.toArray(CodecReader[]::new));
    }
  }

  // -------------------------------------------------------------------------
  // Documents and configuration
  // -------------------------------------------------------------------------

  /** The index {@code addIndexes} adds: one segment of two documents. */
  private static Directory other() throws IOException {
    Directory dir = new ByteBuffersDirectory();
    IndexWriterConfig config =
        new IndexWriterConfig(null)
            .setMergePolicy(NoMergePolicy.INSTANCE)
            .setMergeScheduler(new SerialMergeScheduler());
    try (IndexWriter writer = new IndexWriter(dir, config)) {
      writer.addDocument(document(new Faults(false, false, false), 40));
      writer.addDocument(document(new Faults(false, false, false), 41));
    }
    return dir;
  }

  private static IndexWriterConfig config(Faults faults) {
    LogDocMergePolicy policy = new LogDocMergePolicy();
    policy.setMergeFactor(3);
    policy.setNoCFSRatio(1.0);
    IndexWriterConfig config =
        new IndexWriterConfig(null)
            .setInfoStream(new FaultyInfoStream(faults))
            .setMergePolicy(new FaultyMergePolicy(policy, faults))
            .setMergeScheduler(new SerialMergeScheduler())
            .setLeafSorter(
                (a, b) -> {
                  faults.hit("sorter", "compare");
                  return 0;
                });
    config.setMergedSegmentWarmer(_ -> faults.hit("warmer", "warm"));
    if (faults.allFields) {
      config.setSimilarity(new FaultySimilarity(faults));
    }
    if (faults.sorted) {
      config.setParentField("parent");
      config.setIndexSort(new Sort(new SortField("order", SortField.Type.LONG)));
    }
    return config;
  }

  private static Term id(int id) {
    return new Term("id", Integer.toString(id));
  }

  private static Document document(Faults faults, int id) {
    Document document = new Document();
    document.add(new StringField("id", Integer.toString(id), Field.Store.YES));
    document.add(new TextField("text", new FaultyStream(faults)));
    document.add(new NumericDocValuesField("price", id));
    if (faults.allFields) {
      document.add(new NumericDocValuesField("order", -id));
      document.add(new FaultyStoredField(faults));
      document.add(
          new StoredField("input", new StoredFieldDataInput(new FaultyDataInput(faults), 3)));
      document.add(new Field("vectors", new FaultyTermStream(faults), VECTORS));
      document.add(new LongPoint("point", id));
      document.add(new KnnFloatVectorField("vector", new float[] {id, 1}));
    }
    return document;
  }

  /** A field with positions, payloads and term vectors of both. */
  private static final FieldType VECTORS = new FieldType(TextField.TYPE_NOT_STORED);

  /** A keyword stored, indexed and in the doc values. */
  private static final FieldType KEYWORD = new FieldType();

  static {
    VECTORS.setStoreTermVectors(true);
    VECTORS.setStoreTermVectorPositions(true);
    VECTORS.setStoreTermVectorPayloads(true);
    VECTORS.freeze();
    KEYWORD.setStored(true);
    KEYWORD.setTokenized(false);
    KEYWORD.setOmitNorms(true);
    KEYWORD.setIndexOptions(IndexOptions.DOCS);
    KEYWORD.setDocValuesType(DocValuesType.SORTED);
    KEYWORD.freeze();
  }

  /** The documents of a batch, whose iterator is a point too. */
  private static Iterable<Document> documents(Faults faults, int from, int to) {
    return () ->
        new Iterator<>() {
          private int next = from;

          @Override
          public boolean hasNext() {
            return next < to;
          }

          @Override
          public Document next() {
            faults.hit("documents", "next " + (next - from));
            return document(faults, next++);
          }
        };
  }

  // -------------------------------------------------------------------------
  // The points
  // -------------------------------------------------------------------------

  /** Throws once, at the first call that matches the point. */
  private static final class Faults {
    private final boolean error;
    private final boolean allFields;
    private final boolean sorted;
    private volatile String point;

    Faults(boolean error, boolean allFields, boolean sorted) {
      this.error = error;
      this.allFields = allFields;
      this.sorted = sorted;
    }

    void arm(String point) {
      this.point = point;
    }

    void hit(String source, String text) {
      String point = this.point;
      if (point == null) {
        return;
      }
      int bar = point.indexOf('|');
      if (point.substring(0, bar).equals(source) && text.contains(point.substring(bar + 1))) {
        this.point = null;
        if (error) {
          throw new AssertionError("fault");
        }
        throw new RuntimeException("fault");
      }
    }
  }

  private static final class FaultyInfoStream extends InfoStream {
    private final Faults faults;

    FaultyInfoStream(Faults faults) {
      this.faults = faults;
    }

    @Override
    public void message(String component, String message) {
      faults.hit(component, message);
    }

    @Override
    public boolean isEnabled(String component) {
      return COMPONENTS.contains(component);
    }

    @Override
    public void close() {}
  }

  private static final class TestPointsWriter extends IndexWriter {
    TestPointsWriter(Directory dir, IndexWriterConfig config) throws IOException {
      super(dir, config);
    }

    @Override
    protected boolean isEnableTestPoints() {
      return true;
    }
  }

  private static final class FaultyStream extends TokenStream {
    private final CharTermAttribute term = addAttribute(CharTermAttribute.class);
    private final Faults faults;
    private int next;

    FaultyStream(Faults faults) {
      this.faults = faults;
    }

    @Override
    public void reset() throws IOException {
      faults.hit("stream", "reset");
      next = 0;
    }

    @Override
    public boolean incrementToken() {
      clearAttributes();
      faults.hit("stream", "token " + next);
      if (next == 2) {
        return false;
      }
      term.append("t").append(Integer.toString(next++));
      return true;
    }

    @Override
    public void end() throws IOException {
      faults.hit("stream", "end");
      super.end();
    }

    @Override
    public void close() {
      faults.hit("stream", "close");
    }
  }

  /** One token whose term and payload are points. */
  private static final class FaultyTermStream extends TokenStream {
    private boolean done;

    FaultyTermStream(Faults faults) {
      addAttributeImpl(new FaultyTerm(faults));
    }

    @Override
    public void reset() {
      done = false;
    }

    @Override
    public boolean incrementToken() {
      if (done) {
        return false;
      }
      done = true;
      return true;
    }
  }

  private static final class FaultyTerm extends AttributeImpl
      implements TermToBytesRefAttribute, PayloadAttribute {
    private final Faults faults;
    private final BytesRef bytes = new BytesRef("term");

    FaultyTerm(Faults faults) {
      this.faults = faults;
    }

    @Override
    public BytesRef getBytesRef() {
      faults.hit("term", "bytes");
      return bytes;
    }

    @Override
    public BytesRef getPayload() {
      faults.hit("term", "payload");
      return bytes;
    }

    @Override
    public void setPayload(BytesRef payload) {}

    @Override
    public void clear() {}

    @Override
    public void reflectWith(AttributeReflector reflector) {}

    @Override
    public void copyTo(AttributeImpl target) {}
  }

  /** A stored field whose value is a point. */
  private static final class FaultyStoredField extends StoredField {
    private final Faults faults;

    FaultyStoredField(Faults faults) {
      super("value", "value");
      this.faults = faults;
    }

    @Override
    public StoredValue storedValue() {
      faults.hit("stored", "value");
      return super.storedValue();
    }
  }

  private static final class FaultyDataInput extends DataInput {
    private final Faults faults;

    FaultyDataInput(Faults faults) {
      this.faults = faults;
    }

    @Override
    public byte readByte() {
      faults.hit("input", "read");
      return 1;
    }

    @Override
    public void readBytes(byte[] b, int offset, int len) {
      faults.hit("input", "read");
      java.util.Arrays.fill(b, offset, offset + len, (byte) 1);
    }

    @Override
    public void skipBytes(long numBytes) {}
  }

  private static final class FaultySimilarity extends Similarity {
    private final Similarity in = new BM25Similarity();
    private final Faults faults;

    FaultySimilarity(Faults faults) {
      this.faults = faults;
    }

    @Override
    public long computeNorm(FieldInvertState state) {
      faults.hit("similarity", "norm");
      return super.computeNorm(state);
    }

    @Override
    public SimScorer scorer(
        float boost, CollectionStatistics collectionStats, TermStatistics... termStats) {
      return in.scorer(boost, collectionStats, termStats);
    }
  }

  /** One keyword for each of the two documents of {@link FaultyColumns}. */
  private static final class FaultyKeywords extends DictionaryColumn {
    private final Faults faults;

    FaultyKeywords(Faults faults) {
      super("kind", KEYWORD, Density.DENSE, List.of(new BytesRef("a"), new BytesRef("b")));
      this.faults = faults;
    }

    @Override
    public OrdinalsTupleCursor tuples() {
      return new OrdinalsTupleCursor() {
        private int doc = -1;

        @Override
        public int nextDoc() {
          faults.hit("keywords", "tuple " + ++doc);
          return doc < 2 ? doc : DocIdSetIterator.NO_MORE_DOCS;
        }

        @Override
        public int ordValue() {
          return doc;
        }
      };
    }

    @Override
    public OrdinalsCursor values() {
      return new OrdinalsCursor(2) {
        private int next;

        @Override
        public int nextOrd() {
          faults.hit("keywords", "value " + next);
          return next++;
        }
      };
    }
  }

  /** Two documents, without a field or with a keyword, whose columns are a point. */
  private static final class FaultyColumns extends ColumnBatch {
    private final Faults faults;

    FaultyColumns(Faults faults) {
      this.faults = faults;
    }

    @Override
    public int numDocs() {
      return 2;
    }

    @Override
    public Iterable<Column> columns() {
      faults.hit("columns", "columns");
      return faults.allFields ? List.of(new FaultyKeywords(faults)) : List.of();
    }
  }

  private static final class FaultyDirectory extends FilterDirectory {
    private final Faults faults;

    FaultyDirectory(Directory in, Faults faults) {
      super(in);
      this.faults = faults;
    }

    @Override
    public IndexOutput createOutput(String name, IOContext context) throws IOException {
      faults.hit("create", name);
      return super.createOutput(name, context);
    }

    @Override
    public IndexOutput createTempOutput(String prefix, String suffix, IOContext context)
        throws IOException {
      faults.hit("temp", prefix + " " + suffix);
      return super.createTempOutput(prefix, suffix, context);
    }

    @Override
    public IndexInput openInput(String name, IOContext context) throws IOException {
      faults.hit("open", name);
      return super.openInput(name, context);
    }

    @Override
    public void deleteFile(String name) throws IOException {
      faults.hit("remove", name);
      super.deleteFile(name);
    }

    @Override
    public void sync(Collection<String> names) throws IOException {
      faults.hit("sync", "files");
      super.sync(names);
    }

    @Override
    public void syncMetaData() throws IOException {
      faults.hit("sync", "metadata");
      super.syncMetaData();
    }

    @Override
    public void rename(String source, String dest) throws IOException {
      faults.hit("rename", dest);
      super.rename(source, dest);
    }
  }

  private static final class FaultyMergePolicy extends FilterMergePolicy {
    private final Faults faults;

    FaultyMergePolicy(MergePolicy in, Faults faults) {
      super(in);
      this.faults = faults;
    }

    @Override
    public MergeSpecification findMerges(
        MergeTrigger trigger, SegmentInfos infos, MergeContext context) throws IOException {
      faults.hit("policy", "findMerges");
      return super.findMerges(trigger, infos, context);
    }

    @Override
    public MergeSpecification findMerges(CodecReader... readers) throws IOException {
      faults.hit("policy", "readers");
      return super.findMerges(readers);
    }

    @Override
    public MergeSpecification findForcedMerges(
        SegmentInfos infos,
        int maxSegmentCount,
        Map<SegmentCommitInfo, Boolean> segmentsToMerge,
        MergeContext context)
        throws IOException {
      faults.hit("policy", "findForcedMerges");
      return super.findForcedMerges(infos, maxSegmentCount, segmentsToMerge, context);
    }

    @Override
    public boolean useCompoundFile(
        SegmentInfos infos, SegmentCommitInfo mergedInfo, MergeContext context)
        throws IOException {
      faults.hit("policy", "useCompoundFile");
      return super.useCompoundFile(infos, mergedInfo, context);
    }

    @Override
    public boolean keepFullyDeletedSegment(IOSupplier<CodecReader> supplier) throws IOException {
      faults.hit("policy", "keepFullyDeletedSegment");
      return super.keepFullyDeletedSegment(supplier);
    }

    @Override
    public int numDeletesToMerge(
        SegmentCommitInfo info, int delCount, IOSupplier<CodecReader> supplier)
        throws IOException {
      faults.hit("policy", "numDeletesToMerge");
      return super.numDeletesToMerge(info, delCount, supplier);
    }
  }

  // -------------------------------------------------------------------------
  // The log
  // -------------------------------------------------------------------------

  /**
   * The throwable, without the message of the assertions of Lucene and of the {@code
   * NullPointerException}s of the JVM, whose texts are not Lucene's.
   */
  private static String describe(Throwable t) {
    boolean classOnly =
        t instanceof NullPointerException
            || (t instanceof AssertionError && "fault".equals(t.getMessage()) == false);
    return classOnly ? t.getClass().getName() : String.valueOf(t);
  }

  private interface Action {
    void run() throws Exception;
  }

  private static final class Log {
    private final List<String> lines = new ArrayList<>();

    synchronized void line(String line) {
      lines.add(line);
    }

    void attempt(String name, Action action) {
      try {
        action.run();
      } catch (Throwable t) {
        line(name + " threw " + describe(t));
        return;
      }
      line(name + " completed");
    }
  }
}
