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

import java.io.ByteArrayOutputStream;
import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.PrintStream;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.HashMap;
import java.util.HexFormat;
import java.util.List;
import java.util.Map;
import java.util.Random;
import java.util.Set;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import org.apache.lucene.analysis.standard.StandardAnalyzer;
import org.apache.lucene.codecs.Codec;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.StringField;
import org.apache.lucene.document.TextField;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.LogDocMergePolicy;
import org.apache.lucene.index.NoMergePolicy;
import org.apache.lucene.index.SegmentCommitInfo;
import org.apache.lucene.index.SegmentInfos;
import org.apache.lucene.index.SerialMergeScheduler;
import org.apache.lucene.index.Term;
import org.apache.lucene.replicator.nrt.CopyJob;
import org.apache.lucene.replicator.nrt.CopyOneFile;
import org.apache.lucene.replicator.nrt.CopyState;
import org.apache.lucene.replicator.nrt.FileMetaData;
import org.apache.lucene.replicator.nrt.Node;
import org.apache.lucene.replicator.nrt.PrimaryNode;
import org.apache.lucene.replicator.nrt.ReplicaNode;
import org.apache.lucene.search.IndexSearcher;
import org.apache.lucene.search.MatchAllDocsQuery;
import org.apache.lucene.store.BufferedChecksumIndexInput;
import org.apache.lucene.store.ByteBuffersDataInput;
import org.apache.lucene.store.ByteBuffersIndexInput;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FSDirectory;
import org.apache.lucene.store.FilterDirectory;
import org.apache.lucene.store.IOContext;
import org.apache.lucene.store.IndexInput;
import org.apache.lucene.store.Lock;
import org.apache.lucene.util.StringHelper;

/**
 * The Java side of the oracle harness for {@code lucene/replicator} (rmp #798, {@code
 * tests/sprint17_oracle/mod.rs}): {@code main(seed, scenario, input, args...)} prints the dump of
 * the scenario, which Rucene's test computes from the same seed.
 *
 * <p>Only the public API of the module is used, so the program runs both compiled and from source.
 * The Rust side repeats each scenario method statement by statement: the draws from {@code
 * java.util.Random(seed)} are made in the order written, one per statement.
 *
 * <h2>Common rules</h2>
 *
 * <ul>
 *   <li>{@code main} names its thread {@code oracle} and sets {@code Node.globalStartNS} to the
 *       current {@code System.nanoTime()}. The Rust side runs the scenario in a thread named {@code
 *       oracle}.
 *   <li><b>Documents</b> ({@link #doc}): {@code docid} ({@code StringField}, stored); {@code body}
 *       ({@code TextField}, not stored), {@code Corpus.text(r, 3 + r.nextInt(10))}; when {@code
 *       r.nextInt(4) == 0}, {@code marker=marker} ({@code StringField}, not stored).
 *   <li><b>Index-writer configuration</b> ({@link #config}): {@code StandardAnalyzer}, codec {@code
 *       Lucene104}, {@code SerialMergeScheduler}, {@code maxBufferedDocs=1000}, {@code
 *       maxFullFlushMergeWaitMillis=0}, {@code useCompoundFile=cfs}; merge policy {@code
 *       LogDocMergePolicy} with {@code mergeFactor=3} and {@code noCFSRatio} 1 or 0 by {@code cfs},
 *       or {@code NoMergePolicy}. Directories are {@code FSDirectory.open}.
 *   <li><b>Hexadecimal</b> is lower case. Maps and sets are printed sorted, by {@code
 *       TreeMap.toString()} and {@code TreeSet.toString()}.
 *   <li><b>Exceptions</b> ({@link #attempt}): {@code <what>: <simple class name>: <message>}, or
 *       {@code <what>: ok}. The message is masked as log text is.
 *   <li><b>Log lines</b> ({@link Log}): what the nodes print to their stream, drained after each
 *       step, one {@code log} line per message, its further lines as {@code log+}. Masked:
 *       <ul>
 *         <li>the two times, to {@code <t>:}, only when their format and width are those of {@code
 *             %5.3fs %5.1fs:}; the state, the node name and the thread name stay, padding included;
 *         <li>the scratch directory, to {@code <dir>}; {@code @} and a hexadecimal hash code, to
 *             {@code @<hash>};
 *         <li>durations, to {@code <t>}; the byte count in "took ... for N", and the length of
 *             {@code .si} files, to {@code <n>}: the diagnostics of a {@code .si} name the JVM;
 *         <li>the body of the {@code IWC:} message (the writer's configuration) and of the stack
 *             traces after {@code exc on init:}, {@code exc on start:} and {@code init: exception}:
 *             dropped.
 *       </ul>
 *       The elements of a printed list or map are sorted, and so is each run of consecutive
 *       per-file messages of one kind ({@link Log#PER_FILE}): Java prints them in hash order, and
 *       {@code Set.copyOf} salts that order in each JVM. A run of equal {@code pendingCopies}
 *       messages is printed once.
 *   <li>{@link #infos} prints a {@code SegmentInfos}. With {@code ids}, it prints every value,
 *       including the random ids and the diagnostics (the timestamp masked): use it only when both
 *       engines read the same bytes and directory.
 * </ul>
 *
 * <h2>Sub-commands without arguments</h2>
 *
 * <ul>
 *   <li>{@code bytes-to-string}: {@code Node.bytesToString} at and around each threshold, on exact
 *       ties of the {@code %.1f} rounding (Java rounds half up), and on 200 random values. Lines:
 *       {@code <bytes> -> <text>}.
 *   <li>{@code node-message}: both static {@code Node.nodeMessage} and {@code Node.message} of a
 *       plain node, on thread names shorter than, equal to and longer than the padding, on texts
 *       with {@code %} and line breaks, and on a null stream (prints nothing). Log lines.
 *   <li>{@code to-string}: 20 random {@code CopyState} and {@code FileMetaData}. One line each.
 *   <li>{@code primary}: the life cycle and values of a {@code PrimaryNode}; see {@link #primary}.
 *   <li>{@code replica}: the life cycle of a {@code ReplicaNode} that copies from a primary of the
 *       same process; see {@link #replica}.
 *   <li>{@code errors}: the exceptions of both nodes; see {@link #errors}.
 *   <li>{@code launched-job}: the job {@code newNRTPoint} launches when {@code curNRTCopy} changes
 *       while its job starts; see {@link #launchedJob}.
 * </ul>
 *
 * <h2>Sub-commands on a shared directory</h2>
 *
 * The first argument is a directory, which the caller creates and deletes. Never run two engines on
 * it at the same time: {@code write-infos} and {@code open-infos} take its write lock.
 *
 * <ul>
 *   <li>{@code write-infos <dir>}: builds an index through a {@code PrimaryNode} in the empty {@code
 *       dir}, commits it, and prints {@code gen <gen>}, {@code version <version>}, {@code bytes
 *       <infosBytes in hex>}, then {@link #infos} with ids of those bytes read back. The Rust side
 *       decodes the {@code bytes} line with its own {@code SegmentInfos::read_commit} on {@code dir}
 *       and must print the same lines.
 *   <li>{@code read-infos <dir> <gen>}: decodes {@code infosBytes} written by the other engine: the
 *       input is their hexadecimal text, {@code dir} the committed index they describe and {@code
 *       gen} the generation of the {@code CopyState}. Prints {@link #infos} with ids. The Rust side
 *       builds the index as {@code write-infos} does, passes its bytes with {@code run_with_input}
 *       and compares with what it decodes itself.
 *   <li>{@code open-infos <dir>}: opens a {@code PrimaryNode} on the committed index of {@code dir}
 *       (either engine's), changes nothing, and prints {@code gen}, {@code version}, {@code bytes}
 *       and the values of the copy state. {@code SegmentInfos.write} draws a new random id for the
 *       header at each call, so in {@code bytes} the 16 bytes of that id and the 8 bytes of the
 *       checksum that covers them are printed as {@code .}; all others must be equal.
 *   <li>{@code metadata <dir>}: {@code Node.readLocalFileMetaData} on every file of {@code dir}
 *       (either engine's index), then on altered copies of one drawn file; see {@link #metadata}.
 *       Prints the header and footer in hexadecimal, the length and the checksum, or {@code null},
 *       with the log lines. {@code dir} is not changed.
 * </ul>
 */
public class ReplicatorOracle {
  /** The seeded generators of the harness (`tests/sprint17_oracle/mod.rs`, `corpus`). */
  static final class Corpus {
    static final String[] VOCABULARY = {
      "the", "of", "and", "to", "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf",
      "hotel", "india", "juliet", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec",
      "romeo", "sierra", "tango", "uniform", "victor", "whiskey", "xray", "yankee", "zulu"
    };

    static String word(Random r) {
      return VOCABULARY[r.nextInt(VOCABULARY.length)];
    }

    static String text(Random r, int n) {
      StringBuilder sb = new StringBuilder();
      for (int i = 0; i < n; i++) {
        if (i > 0) sb.append(' ');
        sb.append(word(r));
      }
      return sb.toString();
    }
  }

  static final HexFormat HEX = HexFormat.of();

  public static void main(String[] args) throws Exception {
    Thread.currentThread().setName("oracle");
    Node.globalStartNS = System.nanoTime();
    long seed = Long.parseLong(args[0]);
    String scenario = args[1];
    String input =
        args[2].equals("-") ? null : Files.readString(Path.of(args[2]), StandardCharsets.UTF_8);
    String[] rest = Arrays.copyOfRange(args, 3, args.length);
    PrintStream out =
        new PrintStream(new FileOutputStream(FileDescriptor.out), false, StandardCharsets.UTF_8);
    run(scenario, new Random(seed), input, rest, out);
    out.flush();
  }

  static void run(String scenario, Random r, String input, String[] args, PrintStream out)
      throws Exception {
    switch (scenario) {
      case "bytes-to-string" -> bytesToString(r, out);
      case "node-message" -> nodeMessage(r, out);
      case "to-string" -> toStrings(r, out);
      case "primary" -> primary(r, out);
      case "replica" -> replica(r, out);
      case "errors" -> errors(r, out);
      case "launched-job" -> launchedJob(r, out);
      case "write-infos" -> writeInfos(r, Path.of(args[0]), out);
      case "read-infos" -> readInfos(input, Path.of(args[0]), Long.parseLong(args[1]), out);
      case "open-infos" -> openInfos(r, Path.of(args[0]), out);
      case "metadata" -> metadata(r, Path.of(args[0]), out);
      default -> throw new IllegalArgumentException("unknown scenario: " + scenario);
    }
  }

  // ---------------------------------------------------------------------------
  // Shared by the scenarios
  // ---------------------------------------------------------------------------

  /** A new directory of the working directory, with symbolic links resolved. */
  static Path scratch() throws IOException {
    return Files.createTempDirectory(Path.of("").toAbsolutePath(), "oracle").toRealPath();
  }

  static IndexWriterConfig config(boolean cfs, boolean merges) {
    IndexWriterConfig iwc = new IndexWriterConfig(new StandardAnalyzer());
    iwc.setCodec(Codec.forName("Lucene104"));
    iwc.setMergeScheduler(new SerialMergeScheduler());
    iwc.setMaxBufferedDocs(1000);
    iwc.setMaxFullFlushMergeWaitMillis(0);
    iwc.setUseCompoundFile(cfs);
    if (merges) {
      LogDocMergePolicy policy = new LogDocMergePolicy();
      policy.setMergeFactor(3);
      policy.setNoCFSRatio(cfs ? 1.0 : 0.0);
      iwc.setMergePolicy(policy);
    } else {
      iwc.setMergePolicy(NoMergePolicy.INSTANCE);
    }
    return iwc;
  }

  static Document doc(Random r, int docid) {
    Document doc = new Document();
    doc.add(new StringField("docid", Integer.toString(docid), Field.Store.YES));
    int words = 3 + r.nextInt(10);
    doc.add(new TextField("body", Corpus.text(r, words), Field.Store.NO));
    if (r.nextInt(4) == 0) {
      doc.add(new StringField("marker", "marker", Field.Store.NO));
    }
    return doc;
  }

  /** Adds {@code count} documents, whose ids start at {@code first}. */
  static void add(IndexWriter writer, Random r, int first, int count) throws IOException {
    for (int i = 0; i < count; i++) {
      writer.addDocument(doc(r, first + i));
    }
  }

  static Term docid(int id) {
    return new Term("docid", Integer.toString(id));
  }

  interface Action {
    void run() throws Exception;
  }

  /** Runs {@code action} and prints its exception, or {@code ok}. */
  static void attempt(PrintStream out, Log log, String what, Action action) {
    String result;
    try {
      action.run();
      result = "ok";
    } catch (Exception e) {
      result = e.getClass().getSimpleName() + ": " + log.mask(String.valueOf(e.getMessage()));
    }
    out.println(what + ": " + result);
  }

  /** The stream of the nodes, printed with the masks the class comment lists. */
  static final class Log {
    static final Pattern TIMES =
        Pattern.compile("^\\d+\\.\\d{3}s (?:  \\d| \\d{2}|\\d{3,})\\.\\ds:");

    /** The messages printed once per file, in hash order. */
    static final Pattern PER_FILE =
        Pattern.compile(
            "\\] (?:file \\S+( has length=|: will copy \\[)"
                + "|(removing unreferenced file )\""
                + "|(will delete new file )\""
                + "|(will delete unknown file )\")");

    private static final Pattern LIST =
        Pattern.compile("([\\[{])([^\\[\\]{}]*, [^\\[\\]{}]*)([\\]}])");

    private final ByteArrayOutputStream bytes = new ByteArrayOutputStream();
    private final List<String> roots = new ArrayList<>();
    final PrintStream stream = new PrintStream(bytes, true, StandardCharsets.UTF_8);

    /** Registers a directory to print as {@code <dir>}. */
    Path root(Path path) {
      roots.add(path.toString());
      return path;
    }

    String mask(String text) {
      for (String root : roots) {
        text = text.replace(root, "<dir>");
      }
      text = text.replaceAll("@[0-9a-f]+", "@<hash>");
      text = text.replaceAll("took \\d+\\.\\d{3}(s| sec)", "took <t>$1");
      text = text.replaceAll("(took <t>s for )\\d+(\\.\\d)? (b|KB|MB|GB)", "$1<n>");
      text = text.replaceAll(", \\d+\\.\\d{3}ms\\]", ", <t>ms]");
      text = text.replaceAll("(file \\S+\\.si(?:_\\S+)? has length=).*", "$1<n>");
      text = text.replaceAll("(file \\S+\\.si: start copying .* length=).*", "$1<n>");
      text = text.replaceAll("(file \\S+\\.si: done copying \\[)[^,]*", "$1<n>");
      return LIST.matcher(text)
          .replaceAll(
              m -> {
                String[] elements = m.group(2).split(", ");
                if (m.group(2).contains("<t>") == false) {
                  Arrays.sort(elements);
                }
                return Matcher.quoteReplacement(
                    m.group(1) + String.join(", ", elements) + m.group(3));
              });
    }

    /** Prints, masked, what the nodes printed since the last call. */
    void drain(PrintStream out) {
      String text = bytes.toString(StandardCharsets.UTF_8);
      bytes.reset();
      if (text.isEmpty()) {
        return;
      }
      if (text.endsWith("\n")) {
        text = text.substring(0, text.length() - 1);
      }
      List<String> records = new ArrayList<>();
      boolean skip = false;
      for (String line : text.split("\n", -1)) {
        Matcher times = TIMES.matcher(line);
        if (times.find()) {
          String record = mask(line.substring(times.end()));
          records.add("log <t>:" + record);
          skip =
              record.endsWith("] IWC:")
                  || record.endsWith("] exc on init:")
                  || record.endsWith("] exc on start:")
                  || record.endsWith("] init: exception");
        } else if (skip == false) {
          String more = "log+ " + mask(line);
          if (records.isEmpty()) {
            records.add(more);
          } else {
            int last = records.size() - 1;
            records.set(last, records.get(last) + "\n" + more);
          }
        }
      }

      int i = 0;
      while (i < records.size()) {
        String kind = kind(records.get(i));
        int end = i + 1;
        while (kind != null && end < records.size() && kind.equals(kind(records.get(end)))) {
          end++;
        }
        List<String> run = new ArrayList<>(records.subList(i, end));
        run.sort(null);
        if ("pendingCopies".equals(kind)) {
          run = new ArrayList<>(new TreeSet<>(run));
        }
        for (String record : run) {
          out.println(record);
        }
        i = end;
      }
    }

    private static String kind(String record) {
      if (record.contains("] pendingCopies: ")) {
        return "pendingCopies";
      }
      Matcher m = PER_FILE.matcher(record);
      if (m.find() == false) {
        return null;
      }
      for (int group = 1; group <= m.groupCount(); group++) {
        if (m.group(group) != null) {
          return m.group(group);
        }
      }
      return null;
    }
  }

  /** Prints {@code infos}: one line, then one line per segment and one for its files. */
  static void infos(PrintStream out, SegmentInfos infos, boolean ids) throws IOException {
    out.println(
        "infos version="
            + infos.getVersion()
            + " gen="
            + infos.getGeneration()
            + " lastGen="
            + infos.getLastGeneration()
            + " counter="
            + infos.counter
            + " created="
            + infos.getIndexCreatedVersionMajor()
            + " lucene="
            + infos.getCommitLuceneVersion()
            + " minSegment="
            + infos.getMinSegmentLuceneVersion()
            + " size="
            + infos.size()
            + " totalMaxDoc="
            + infos.totalMaxDoc()
            + " userData="
            + new TreeMap<>(infos.getUserData())
            + (ids ? " id=" + StringHelper.idToString(infos.getId()) : ""));
    out.println("infos toString " + infos);
    for (SegmentCommitInfo info : infos) {
      out.println(
          "segment "
              + info
              + " maxDoc="
              + info.info.maxDoc()
              + " delCount="
              + info.getDelCount()
              + " softDelCount="
              + info.getSoftDelCount()
              + " delGen="
              + info.getDelGen()
              + " fieldInfosGen="
              + info.getFieldInfosGen()
              + " docValuesGen="
              + info.getDocValuesGen()
              + " cfs="
              + info.info.getUseCompoundFile()
              + " blocks="
              + info.info.getHasBlocks()
              + " codec="
              + info.info.getCodec().getName()
              + " version="
              + info.info.getVersion()
              + " minVersion="
              + info.info.getMinVersion()
              + " sort="
              + info.info.getIndexSort()
              + " attributes="
              + new TreeMap<>(info.info.getAttributes())
              + " source="
              + info.info.getDiagnostics().get("source"));
      out.println("  files " + new TreeSet<>(info.files()));
      if (ids) {
        Map<String, String> diagnostics = new TreeMap<>(info.info.getDiagnostics());
        diagnostics.replace("timestamp", "<t>");
        out.println(
            "  id="
                + StringHelper.idToString(info.info.getId())
                + " commitId="
                + StringHelper.idToString(info.getId())
                + " diagnostics="
                + diagnostics);
      }
    }
  }

  /** {@code ReplicaNode.toIndexInput} and the read that follows it. */
  static SegmentInfos decode(Directory dir, byte[] infosBytes, long gen) throws IOException {
    return SegmentInfos.readCommit(
        dir,
        new BufferedChecksumIndexInput(
            new ByteBuffersIndexInput(
                new ByteBuffersDataInput(Arrays.asList(ByteBuffer.wrap(infosBytes))),
                "SegmentInfos")),
        gen);
  }

  /** The searching version of {@code node} and the number of documents it finds. */
  static String searching(Node node) throws IOException {
    IndexSearcher searcher = node.getSearcherManager().acquire();
    try {
      return "searching version="
          + node.getCurrentSearchingVersion()
          + " hits="
          + searcher.count(MatchAllDocsQuery.INSTANCE);
    } finally {
      node.getSearcherManager().release(searcher);
    }
  }

  /** Logs one message in the node's present state, then drains the log. */
  static void probe(PrintStream out, Log log, Node node, String step) {
    node.message("probe " + step);
    log.drain(out);
    out.println(
        "step "
            + step
            + " node="
            + node
            + " name="
            + node.name()
            + " closed="
            + node.isClosed()
            + " verbose="
            + node.isVerboseFiles());
  }

  /** {@link #probe}, then the values of the primary and of its copy state. */
  static void values(PrintStream out, Log log, OraclePrimary node, String step)
      throws IOException {
    probe(out, log, node, step);
    out.println(
        "primaryGen="
            + node.getPrimaryGen()
            + " lastCommitVersion="
            + node.getLastCommitVersion()
            + " copyStateVersion="
            + node.getCopyStateVersion()
            + " "
            + searching(node));
    CopyState state = node.getCopyState();
    try {
      copyState(out, state);
      infos(out, decode(node.getDirectory(), state.infosBytes(), state.gen()), false);
    } finally {
      node.releaseCopyState(state);
    }
    log.drain(out);
  }

  static void copyState(PrintStream out, CopyState state) {
    out.println(
        state
            + " version="
            + state.version()
            + " gen="
            + state.gen()
            + " primaryGen="
            + state.primaryGen()
            + " infosBytes.length="
            + state.infosBytes().length
            + " completedMergeFiles="
            + new TreeSet<>(state.completedMergeFiles()));
    for (Map.Entry<String, FileMetaData> ent : new TreeMap<>(state.files()).entrySet()) {
      FileMetaData metaData = ent.getValue();
      out.println(
          "  file "
              + ent.getKey()
              + " length="
              + (ent.getKey().endsWith(".si") ? "<n>" : Long.toString(metaData.length()))
              + " header.length="
              + metaData.header().length
              + " footer.length="
              + metaData.footer().length);
    }
  }

  static void list(PrintStream out, Directory dir) throws IOException {
    out.println("directory " + Arrays.toString(dir.listAll()));
  }

  // ---------------------------------------------------------------------------
  // The nodes
  // ---------------------------------------------------------------------------

  /** A node that is neither primary nor replica: only what {@code Node} itself does. */
  static final class OracleNode extends Node {
    OracleNode(int id, Directory dir, PrintStream stream) {
      super(id, dir, null, stream);
    }

    @Override
    public void commit() {}

    @Override
    public boolean isClosed() {
      return false;
    }

    @Override
    public void close() {}
  }

  static final class OraclePrimary extends PrimaryNode {
    OraclePrimary(
        IndexWriter writer, int id, long primaryGen, long forcePrimaryVersion, PrintStream stream)
        throws IOException {
      super(writer, id, primaryGen, forcePrimaryVersion, null, stream);
    }

    IndexWriter writer() {
      return writer;
    }

    @Override
    protected void preCopyMergedSegmentFiles(
        SegmentCommitInfo info, Map<String, FileMetaData> files) {
      message("preCopyMergedSegmentFiles " + info + " files=" + files.keySet());
    }
  }

  /** A replica that copies from a primary of this process, when {@link #copy} is called. */
  static final class OracleReplica extends ReplicaNode {
    private PrimaryNode primary;
    private CopyJob launched;

    /** Whether the next job that starts is replaced in {@code curNRTCopy}. */
    private boolean replaceStarting;

    OracleReplica(int id, Directory dir, PrimaryNode primary, PrintStream stream)
        throws IOException {
      super(id, dir, null, stream);
      this.primary = primary;
    }

    void begin(long curPrimaryGen) throws IOException {
      start(curPrimaryGen);
    }

    /** Runs the launched job, as the jobs thread of a real replica does. */
    void copy() throws Exception {
      CopyJob job = launched;
      launched = null;
      job.runBlocking();
      job.onceDone.run(job);
    }

    @Override
    protected CopyJob newCopyJob(
        String reason,
        Map<String, FileMetaData> files,
        Map<String, FileMetaData> prevFiles,
        boolean highPriority,
        CopyJob.OnceDone onceDone)
        throws IOException {
      CopyState copyState = null;
      if (files == null) {
        copyState = primary.getCopyState();
        files = copyState.files();
      }
      return new LocalCopyJob(reason, files, copyState, this, primary, highPriority, onceDone);
    }

    /** Puts another started job, with the same {@code onceDone}, in {@code curNRTCopy}. */
    void replace(CopyJob starting) throws IOException {
      replaceStarting = false;
      CopyJob other = newCopyJob("replacement", null, lastFileMetaData, true, starting.onceDone);
      other.start();
      curNRTCopy = other;
      // The replaced job never runs, and the primary waits for its copy state when it closes.
      primary.releaseCopyState(starting.getCopyState());
    }

    @Override
    protected void launch(CopyJob job) {
      message("launch " + job);
      launched = job;
    }

    @Override
    protected void sendNewReplica() {
      message("sendNewReplica");
    }
  }

  /** Copies the files, in name order, straight from the directory of the primary. */
  static final class LocalCopyJob extends CopyJob {
    private final CopyState copyState;
    private final PrimaryNode primary;
    private final byte[] buffer = new byte[1024];

    LocalCopyJob(
        String reason,
        Map<String, FileMetaData> files,
        CopyState copyState,
        ReplicaNode dest,
        PrimaryNode primary,
        boolean highPriority,
        OnceDone onceDone)
        throws IOException {
      super(reason, files, dest, highPriority, onceDone);
      this.copyState = copyState;
      this.primary = primary;
    }

    @Override
    public void start() throws IOException {
      for (Map.Entry<String, FileMetaData> ent : toCopy) {
        totBytes += ent.getValue().length();
      }
      dest.message("start " + this + " toCopy=" + getFileNamesToCopy());
      if (((OracleReplica) dest).replaceStarting) {
        ((OracleReplica) dest).replace(this);
      }
    }

    @Override
    public void runBlocking() throws Exception {
      List<Map.Entry<String, FileMetaData>> sorted = new ArrayList<>(toCopy);
      sorted.sort(Map.Entry.comparingByKey());
      for (Map.Entry<String, FileMetaData> ent : sorted) {
        try (IndexInput in =
            primary.getDirectory().openInput(ent.getKey(), IOContext.DEFAULT)) {
          current = new CopyOneFile(in, dest, ent.getKey(), ent.getValue(), buffer);
          while (current.visit() == false) {}
          copiedFiles.put(current.name, current.tmpName);
          totBytesCopied += current.getBytesCopied();
          current = null;
        }
      }
      if (copyState != null) {
        primary.releaseCopyState(copyState);
      }
    }

    @Override
    public void finish() throws IOException {
      for (Map.Entry<String, String> ent : new TreeMap<>(copiedFiles).entrySet()) {
        dest.message("rename file " + ent.getValue() + " to " + ent.getKey());
        dest.getDirectory().rename(ent.getValue(), ent.getKey());
      }
      copiedFiles.clear();
    }

    @Override
    protected CopyOneFile newCopyOneFile(CopyOneFile current) {
      throw new UnsupportedOperationException("no scenario replaces a running job");
    }

    @Override
    public boolean conflicts(CopyJob other) {
      return false;
    }

    @Override
    public boolean getFailed() {
      return exc != null;
    }

    @Override
    public Set<String> getFileNamesToCopy() {
      Set<String> names = new TreeSet<>();
      for (Map.Entry<String, FileMetaData> ent : toCopy) {
        names.add(ent.getKey());
      }
      return names;
    }

    @Override
    public Set<String> getFileNames() {
      return files.keySet();
    }

    @Override
    public CopyState getCopyState() {
      return copyState;
    }

    @Override
    public long getTotalBytesCopied() {
      return totBytesCopied;
    }

    @Override
    public int compareTo(CopyJob other) {
      return Long.compare(ord, other.ord);
    }

    /** Without {@code ord}, which counts the jobs of the whole process. */
    @Override
    public String toString() {
      return "LocalCopyJob(" + reason + " files=" + files.size() + ")";
    }
  }

  /** A directory whose pending deletions the scenario sets. */
  static final class PendingDeletionsDirectory extends FilterDirectory {
    Set<String> pending = Set.of();

    PendingDeletionsDirectory(Directory in) {
      super(in);
    }

    @Override
    public Set<String> getPendingDeletions() {
      return pending;
    }
  }

  // ---------------------------------------------------------------------------
  // The scenarios without arguments
  // ---------------------------------------------------------------------------

  static void bytesToString(Random r, PrintStream out) {
    List<Long> values = new ArrayList<>(List.of(Long.MIN_VALUE, -1025L, -1L, 0L, 1L, 512L));
    for (int shift = 10; shift <= 60; shift += 10) {
      long threshold = 1L << shift;
      values.addAll(List.of(threshold - 1, threshold, threshold + 1));
      // x.25 and x.75: exact in binary, so %.1f meets a tie.
      for (int k = 1; k <= 7; k++) {
        values.add(k * threshold + threshold / 4);
        values.add(k * threshold + threshold / 4 * 3);
      }
    }
    values.add(Long.MAX_VALUE);
    for (int i = 0; i < 200; i++) {
      long bits = r.nextLong();
      int shift = r.nextInt(64);
      values.add(bits >>> shift);
    }
    for (long value : values) {
      out.println(value + " -> " + Node.bytesToString(value));
    }
  }

  static void nodeMessage(Random r, PrintStream out) {
    Log log = new Log();
    String[] threads = {"oracle", "t", "exactly-11c", "a-name-longer-than-eleven"};
    int[] ids = {0, 7, 42, 100, 12345};
    Node.nodeMessage(null, "not printed");
    Node.nodeMessage(null, 1, "not printed");
    new OracleNode(1, null, null).message("not printed");
    for (String thread : threads) {
      Thread.currentThread().setName(thread);
      int words = 1 + r.nextInt(6);
      String text = Corpus.text(r, words);
      for (String message : new String[] {text, "", "100% %d %s " + text, text + "\n  second"}) {
        Node.nodeMessage(log.stream, message);
        for (int id : ids) {
          Node.nodeMessage(log.stream, id, message);
          new OracleNode(id, null, log.stream).message(message);
        }
      }
    }
    Thread.currentThread().setName("oracle");
    log.drain(out);
    for (int id : ids) {
      Node node = new OracleNode(id, null, log.stream);
      out.println(node + " " + node.name() + " verbose=" + node.isVerboseFiles());
    }
  }

  static void toStrings(Random r, PrintStream out) {
    for (int i = 0; i < 20; i++) {
      long version = r.nextLong();
      long gen = r.nextLong();
      long primaryGen = r.nextLong();
      out.println(new CopyState(Map.of(), version, gen, new byte[0], Set.of(), primaryGen, null));
      long length = r.nextLong();
      long checksum = r.nextLong();
      out.println(new FileMetaData(new byte[0], new byte[0], length, checksum));
    }
  }

  /**
   * One primary from an empty directory to its close, then a second one on the same directory with
   * {@code forcePrimaryVersion}.
   */
  static void primary(Random r, PrintStream out) throws Exception {
    Log log = new Log();
    Path path = log.root(scratch());
    boolean cfs = r.nextBoolean();
    int id = r.nextInt(200);
    long primaryGen = r.nextInt(5);

    IndexWriter writer = new IndexWriter(FSDirectory.open(path), config(cfs, true));
    OraclePrimary node = new OraclePrimary(writer, id, primaryGen, -1, log.stream);
    values(out, log, node, "init");

    out.println("flushAndRefresh " + node.flushAndRefresh());
    values(out, log, node, "unchanged");

    int next = 5 + r.nextInt(5);
    add(node.writer(), r, 0, next);
    out.println("flushAndRefresh " + node.flushAndRefresh());
    values(out, log, node, "added");

    int updated = r.nextInt(next);
    node.writer().updateDocument(docid(updated), doc(r, updated));
    int deleted = r.nextInt(next);
    node.writer().deleteDocuments(docid(deleted));
    out.println("flushAndRefresh " + node.flushAndRefresh());
    values(out, log, node, "updated");

    // Before the first commit, the live commit data still holds the initial version.
    node.commit();
    values(out, log, node, "committed");

    // A third segment starts a merge at the end of the flush, after its reader was opened.
    int more = 1 + r.nextInt(5);
    add(node.writer(), r, next, more);
    next += more;
    out.println("flushAndRefresh " + node.flushAndRefresh());
    values(out, log, node, "third segment");

    out.println("flushAndRefresh " + node.flushAndRefresh());
    values(out, log, node, "merged");

    add(node.writer(), r, next, 1);
    next += 1;
    out.println("flushAndRefresh " + node.flushAndRefresh());
    node.writer().forceMerge(1);
    values(out, log, node, "before the forced merge is visible");
    out.println("flushAndRefresh " + node.flushAndRefresh());
    values(out, log, node, "forced merge");

    node.commit();
    values(out, log, node, "committed again");
    list(out, node.getDirectory());

    // An unreleased copy state makes close() wait until the timeout.
    node.getCopyState();
    node.setRemoteCloseTimeoutMs(50);
    node.close();
    probe(out, log, node, "closed");

    long force = 100 + r.nextInt(1000);
    writer = new IndexWriter(FSDirectory.open(path), config(cfs, true));
    node = new OraclePrimary(writer, id + 1, primaryGen + 1, force, log.stream);
    values(out, log, node, "reopened with forcePrimaryVersion=" + force);

    add(node.writer(), r, next, 2);
    out.println("flushAndRefresh " + node.flushAndRefresh());
    values(out, log, node, "added after reopening");
    node.commit();
    values(out, log, node, "committed after reopening");
    node.close();
    probe(out, log, node, "closed after reopening");
  }

  static void sync(PrintStream out, Log log, OraclePrimary primary, OracleReplica node, String step)
      throws Exception {
    out.println("flushAndRefresh " + primary.flushAndRefresh());
    CopyJob job = node.newNRTPoint(primary.getPrimaryGen(), primary.getCopyStateVersion());
    out.println("newNRTPoint " + job + " copying=" + node.isCopying());
    probe(out, log, node, step + ": syncing");
    node.copy();
    synced(out, log, node, step);
  }

  static void synced(PrintStream out, Log log, OracleReplica node, String step)
      throws IOException {
    probe(out, log, node, step);
    out.println(searching(node) + " copying=" + node.isCopying());
    list(out, node.getDirectory());
  }

  /**
   * One replica from an empty directory to its close, then a second one on the same directory after
   * a change of primary, which makes {@code start} copy the index before it opens. The primary
   * prints nothing.
   */
  static void replica(Random r, PrintStream out) throws Exception {
    Log log = new Log();
    Path primaryPath = log.root(scratch());
    Path replicaPath = log.root(scratch());
    boolean cfs = r.nextBoolean();
    int id = r.nextInt(200);

    OraclePrimary primary =
        new OraclePrimary(
            new IndexWriter(FSDirectory.open(primaryPath), config(cfs, true)), 0, 0, -1, null);
    OracleReplica node =
        new OracleReplica(id, FSDirectory.open(replicaPath), primary, log.stream);
    probe(out, log, node, "constructed");
    node.begin(0);
    synced(out, log, node, "started");

    int next = 5 + r.nextInt(5);
    add(primary.writer(), r, 0, next);
    sync(out, log, primary, node, "added");
    long version = primary.getCopyStateVersion();

    int deleted = r.nextInt(next);
    primary.writer().deleteDocuments(docid(deleted));
    int more = 1 + r.nextInt(5);
    add(primary.writer(), r, next, more);
    next += more;
    sync(out, log, primary, node, "deleted and added");

    node.commit();
    synced(out, log, node, "committed");

    primary.writer().forceMerge(1);
    sync(out, log, primary, node, "forced merge");

    out.println("same version " + node.newNRTPoint(0, primary.getCopyStateVersion()));
    synced(out, log, node, "same version");
    out.println("older version " + node.newNRTPoint(0, version));
    synced(out, log, node, "older version");

    node.close();
    probe(out, log, node, "closed");
    attempt(out, log, "newNRTPoint after close", () -> newPoint(node));
    try (Directory dir = FSDirectory.open(replicaPath)) {
      list(out, dir);
      infos(out, SegmentInfos.readLatestCommit(dir), false);
    }

    primary.commit();
    long force = primary.getCopyStateVersion() + 10;
    primary.close();
    OraclePrimary primary2 =
        new OraclePrimary(
            new IndexWriter(FSDirectory.open(primaryPath), config(cfs, true)), 1, 1, force, null);
    add(primary2.writer(), r, next, 2);
    next += 2;
    out.println("flushAndRefresh " + primary2.flushAndRefresh());

    OracleReplica node2 =
        new OracleReplica(id, FSDirectory.open(replicaPath), primary2, log.stream);
    node2.begin(1);
    synced(out, log, node2, "restarted after a change of primary");

    // Files reported one by one are left out from here on.
    node2.setVerboseFiles(false);
    add(primary2.writer(), r, next, 1);
    sync(out, log, primary2, node2, "not verbose");
    node2.close();
    probe(out, log, node2, "closed again");
    primary2.close();
  }

  static void newPoint(OracleReplica node) throws IOException {
    node.newNRTPoint(0, Long.MAX_VALUE);
  }

  static void errors(Random r, PrintStream out) throws Exception {
    Log log = new Log();
    int id = r.nextInt(200);
    int docs = 1 + r.nextInt(5);

    // PrimaryNode
    Path primaryPath = log.root(scratch());
    OraclePrimary primary =
        new OraclePrimary(
            new IndexWriter(FSDirectory.open(primaryPath), config(true, false)), id, 0, -1, null);
    out.println("remoteCloseTimeoutMs " + primary.getRemoteCloseTimeoutMs());
    for (int timeout : new int[] {-2, Integer.MIN_VALUE, 0, 1234, -1}) {
      attempt(
          out,
          log,
          "setRemoteCloseTimeoutMs(" + timeout + ")",
          () -> primary.setRemoteCloseTimeoutMs(timeout));
      out.println("remoteCloseTimeoutMs " + primary.getRemoteCloseTimeoutMs());
    }
    add(primary.writer(), r, 0, docs);
    primary.flushAndRefresh();

    // ReplicaNode: a directory with pending deletions, refused before anything is logged
    Path replicaPath = log.root(scratch());
    PendingDeletionsDirectory dir = new PendingDeletionsDirectory(FSDirectory.open(replicaPath));
    dir.pending = Set.of("_0.cfs");
    attempt(
        out,
        log,
        "pending deletions",
        () -> new OracleReplica(id, dir, primary, log.stream).close());
    log.drain(out);

    // The write lock is taken: init fails, and closes a node that has no searcher manager
    try (Directory other = FSDirectory.open(replicaPath);
        Lock lock = other.obtainLock(IndexWriter.WRITE_LOCK_NAME)) {
      lock.ensureValid();
      attempt(
          out,
          log,
          "write lock held",
          () ->
              new OracleReplica(id, FSDirectory.open(replicaPath), primary, log.stream).close());
    }
    log.drain(out);

    // start twice, the files being copied, and the calls after close
    dir.pending = Set.of();
    OracleReplica node = new OracleReplica(id, dir, primary, log.stream);
    node.begin(0);
    attempt(out, log, "start twice", () -> node.begin(0));
    attempt(out, log, "startCopyFile", () -> node.startCopyFile("_0.cfs"));
    attempt(out, log, "startCopyFile twice", () -> node.startCopyFile("_0.cfs"));
    attempt(out, log, "finishCopyFile", () -> node.finishCopyFile("_0.cfs"));
    attempt(out, log, "finishCopyFile twice", () -> node.finishCopyFile("_0.cfs"));
    sync(out, log, primary, node, "synced");
    node.commit();
    node.close();
    probe(out, log, node, "closed");
    attempt(out, log, "newNRTPoint after close", () -> newPoint(node));
    attempt(out, log, "start after close", () -> node.begin(0));
    log.drain(out);

    // The commit point cannot be deleted at a start after a change of primary
    PendingDeletionsDirectory dir2 = new PendingDeletionsDirectory(FSDirectory.open(replicaPath));
    OracleReplica node2 = new OracleReplica(id, dir2, primary, log.stream);
    dir2.pending = Set.of("segments_1");
    attempt(out, log, "replica cannot start", () -> node2.begin(1));
    probe(out, log, node2, "not started");

    primary.close();
    attempt(out, log, "getCopyState after close", () -> primary.getCopyState());
  }

  /**
   * {@code newNRTPoint} launches and returns what {@code curNRTCopy} holds once its job has started
   * ({@code ReplicaNode.java:624-661}), not the job it built: here the job puts another one in the
   * field while it starts.
   */
  static void launchedJob(Random r, PrintStream out) throws Exception {
    Log log = new Log();
    OraclePrimary primary =
        new OraclePrimary(
            new IndexWriter(FSDirectory.open(log.root(scratch())), config(true, false)),
            0,
            0,
            -1,
            null);
    OracleReplica node =
        new OracleReplica(1, FSDirectory.open(log.root(scratch())), primary, log.stream);
    node.begin(0);
    probe(out, log, node, "started");
    add(primary.writer(), r, 0, 1 + r.nextInt(5));
    node.replaceStarting = true;
    sync(out, log, primary, node, "replaced");
    node.close();
    primary.close();
  }

  // ---------------------------------------------------------------------------
  // The scenarios on a shared directory
  // ---------------------------------------------------------------------------

  /**
   * Two to four rounds, each of one to five new documents, then one update and one deletion of drawn
   * ids, then {@code flushAndRefresh}; without merges, so that the commit keeps every file the
   * copy state names.
   */
  static void writeInfos(Random r, Path path, PrintStream out) throws Exception {
    boolean cfs = r.nextBoolean();
    long primaryGen = r.nextInt(5);
    OraclePrimary node =
        new OraclePrimary(
            new IndexWriter(FSDirectory.open(path), config(cfs, false)), 0, primaryGen, -1, null);
    int rounds = 2 + r.nextInt(3);
    int next = 0;
    for (int round = 0; round < rounds; round++) {
      int count = 1 + r.nextInt(5);
      add(node.writer(), r, next, count);
      next += count;
      int updated = r.nextInt(next);
      node.writer().updateDocument(docid(updated), doc(r, updated));
      int deleted = r.nextInt(next);
      node.writer().deleteDocuments(docid(deleted));
      node.flushAndRefresh();
    }
    CopyState state = node.getCopyState();
    node.releaseCopyState(state);
    node.commit();
    out.println("gen " + state.gen());
    out.println("version " + state.version());
    out.println("bytes " + HEX.formatHex(state.infosBytes()));
    infos(out, decode(node.getDirectory(), state.infosBytes(), state.gen()), true);
    node.close();
  }

  static void readInfos(String input, Path path, long gen, PrintStream out) throws Exception {
    try (Directory dir = FSDirectory.open(path)) {
      infos(out, decode(dir, HEX.parseHex(input.trim()), gen), true);
    }
  }

  static void openInfos(Random r, Path path, PrintStream out) throws Exception {
    long primaryGen = r.nextInt(5);
    OraclePrimary node =
        new OraclePrimary(
            new IndexWriter(FSDirectory.open(path), config(true, false)), 0, primaryGen, -1, null);
    CopyState state = node.getCopyState();
    node.releaseCopyState(state);
    out.println("gen " + state.gen());
    out.println("version " + state.version());
    // Index header: magic (4), "segments" (1 + 8), version (4), id (16); footer: checksum (8).
    byte[] bytes = state.infosBytes();
    out.println(
        "bytes "
            + HEX.formatHex(bytes, 0, 17)
            + ".".repeat(32)
            + HEX.formatHex(bytes, 33, bytes.length - 8)
            + ".".repeat(16));
    copyState(out, state);
    node.close();
  }

  static void metadata(PrintStream out, Log log, Node node, String name) {
    attempt(
        out,
        log,
        "read " + name,
        () -> {
          FileMetaData metaData = node.readLocalFileMetaData(name);
          if (metaData == null) {
            out.println("null");
          } else {
            out.println(
                metaData
                    + " length="
                    + metaData.length()
                    + " checksum="
                    + metaData.checksum()
                    + " header="
                    + HEX.formatHex(metaData.header())
                    + " footer="
                    + HEX.formatHex(metaData.footer()));
          }
        });
    log.drain(out);
  }

  /**
   * Every file of {@code path} but {@code write.lock}, in name order; then a missing file; then
   * copies of one drawn file, altered as their names tell; then a missing and a truncated file with
   * {@code setVerboseFiles(false)}, which logs nothing.
   */
  static void metadata(Random r, Path path, PrintStream out) throws Exception {
    Log log = new Log();
    log.root(path.toRealPath());
    List<String> names = new ArrayList<>();
    try (Directory dir = FSDirectory.open(path)) {
      Node node = new OracleNode(1, dir, log.stream);
      for (String name : dir.listAll()) {
        if (name.equals(IndexWriter.WRITE_LOCK_NAME) == false) {
          names.add(name);
          metadata(out, log, node, name);
        }
      }
      metadata(out, log, node, "missing");
    }

    String chosen = names.get(r.nextInt(names.size()));
    byte[] original = Files.readAllBytes(path.resolve(chosen));
    out.println("chosen " + chosen);
    int length = original.length;
    int header = 1 + r.nextInt(16);
    // The id follows the magic (4), the codec name (1 + its length) and the version (4).
    int id = 4 + 1 + original[4] + 4 + r.nextInt(16);
    int bit = r.nextInt(8);
    Map<String, byte[]> altered = new TreeMap<>();
    altered.put("cut_to_0", new byte[0]);
    altered.put("cut_in_header", Arrays.copyOf(original, header));
    altered.put("cut_by_1", Arrays.copyOf(original, length - 1));
    altered.put("cut_by_footer", Arrays.copyOf(original, length - 16));
    altered.put("extended_by_1", Arrays.copyOf(original, length + 1));
    altered.put("flip_header_magic", flip(original, 0, bit));
    altered.put("flip_id", flip(original, id, bit));
    altered.put("flip_footer_magic", flip(original, length - 16, bit));
    altered.put("flip_algorithm", flip(original, length - 9, bit));
    altered.put("flip_checksum_high", flip(original, length - 8, bit));
    altered.put("flip_checksum_low", flip(original, length - 1, bit));

    Path scratch = log.root(scratch());
    for (Map.Entry<String, byte[]> ent : altered.entrySet()) {
      Files.write(scratch.resolve(ent.getKey()), ent.getValue());
    }
    try (Directory dir = FSDirectory.open(scratch)) {
      Node node = new OracleNode(1, dir, log.stream);
      for (String name : altered.keySet()) {
        metadata(out, log, node, name);
      }
      node.setVerboseFiles(false);
      metadata(out, log, node, "missing");
      metadata(out, log, node, "cut_to_0");
      metadata(out, log, node, "flip_id");
    }
  }

  static byte[] flip(byte[] original, int at, int bit) {
    byte[] copy = original.clone();
    copy[at] ^= (byte) (1 << bit);
    return copy;
  }
}
