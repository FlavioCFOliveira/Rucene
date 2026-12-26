package org.apache.lucene.tests.codecs;

import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import org.apache.lucene.codecs.KnnVectorsFormat;
import org.apache.lucene.codecs.PostingsFormat;
import org.apache.lucene.codecs.bitvectors.HnswBitVectorsFormat;
import org.apache.lucene.codecs.hnsw.FlatVectorScorerUtil;
import org.apache.lucene.codecs.lucene104.Lucene104HnswScalarQuantizedVectorsFormat;
import org.apache.lucene.codecs.lucene104.Lucene104ScalarQuantizedVectorsFormat;
import org.apache.lucene.util.quantization.QuantizedByteVectorValues.ScalarEncoding;
import org.apache.lucene.codecs.lucene99.Lucene99FlatVectorsFormat;
import org.apache.lucene.codecs.lucene99.Lucene99HnswVectorsFormat;
import org.apache.lucene.codecs.simpletext.SimpleTextKnnVectorsFormat;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.StringField;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.SegmentReader;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.Directory;
import org.apache.lucene.tests.codecs.asserting.AssertingCodec;
import org.apache.lucene.tests.codecs.asserting.AssertingKnnVectorsFormat;

/**
 * The oracle of the text of {@code PerFieldPostingsFormat}'s reader and of every {@link
 * KnnVectorsFormat} the port has, for {@code
 * crates/rucene-test-framework/tests/format_text_oracle.rs}.
 *
 * <p>The text of a vectors format names the {@code FlatVectorsScorer} of the running
 * vectorization provider, so the rows are recorded once per provider, each in a JVM of its own:
 * {@code scalar}, without the incubator vector module, and {@code panama}, with it. Writes {@code
 * <out>/rucene-test-framework/format_text.tsv}: provider, label, {@code toString()} with every
 * identity hash code as {@code @HASH}.
 */
public final class FormatTextOracle {
  private FormatTextOracle() {}

  public static void main(String[] args) throws Exception {
    if (args[0].equals("--print")) {
      print(args[1], new PrintStream(System.out, true, StandardCharsets.UTF_8));
      return;
    }
    Path dir = Path.of(args[0], "rucene-test-framework");
    Files.createDirectories(dir);
    StringBuilder rows = new StringBuilder("# provider\tlabel\ttoString\n");
    rows.append(child("scalar"));
    rows.append(child("panama", "--add-modules", "jdk.incubator.vector"));
    Files.writeString(dir.resolve("format_text.tsv"), rows);
  }

  private static String child(String provider, String... jvmArgs) throws Exception {
    List<String> command = new ArrayList<>();
    command.add(Path.of(System.getProperty("java.home"), "bin", "java").toString());
    command.addAll(List.of(jvmArgs));
    command.addAll(
        List.of(
            "-cp",
            System.getProperty("java.class.path"),
            FormatTextOracle.class.getName(),
            "--print",
            provider));
    Process process =
        new ProcessBuilder(command).redirectError(ProcessBuilder.Redirect.DISCARD).start();
    String out = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
    if (process.waitFor() != 0) {
      throw new IllegalStateException(provider + " failed");
    }
    return out;
  }

  private static void row(PrintStream out, String provider, String label, Object value) {
    String text = value.toString().replaceAll("@[0-9a-f]+", "@HASH");
    out.println(provider + "\t" + label + "\t" + text);
  }

  private static void print(String provider, PrintStream out) throws Exception {
    row(out, provider, "scorer", FlatVectorScorerUtil.getLucene99FlatVectorsScorer());
    try (Directory dir = new ByteBuffersDirectory()) {
      IndexWriterConfig config = new IndexWriterConfig(null);
      config.setCodec(
          new AssertingCodec() {
            @Override
            public PostingsFormat getPostingsFormatForField(String field) {
              return PostingsFormat.forName(field.equals("direct") ? "Direct" : "Lucene104");
            }
          });
      try (IndexWriter writer = new IndexWriter(dir, config)) {
        Document doc = new Document();
        doc.add(new StringField("direct", "a", Field.Store.NO));
        doc.add(new StringField("first", "b", Field.Store.NO));
        doc.add(new StringField("second", "c", Field.Store.NO));
        writer.addDocument(doc);
      }
      try (DirectoryReader reader = DirectoryReader.open(dir)) {
        SegmentReader segment = (SegmentReader) reader.leaves().get(0).reader();
        row(out, provider, "postings", segment.getPostingsReader());
        row(out, provider, "postings_merge", segment.getPostingsReader().getMergeInstance());
      }
    }
    row(out, provider, "empty", KnnVectorsFormat.EMPTY);
    row(
        out,
        provider,
        "flat",
        new Lucene99FlatVectorsFormat(FlatVectorScorerUtil.getLucene99FlatVectorsScorer()));
    row(out, provider, "hnsw", new Lucene99HnswVectorsFormat());
    row(out, provider, "hnsw_params", new Lucene99HnswVectorsFormat(20, 50, 1, null, 7));
    row(out, provider, "quantized", new Lucene104ScalarQuantizedVectorsFormat());
    row(
        out,
        provider,
        "quantized_nibble",
        new Lucene104ScalarQuantizedVectorsFormat(ScalarEncoding.PACKED_NIBBLE));
    row(out, provider, "quantized_hnsw", new Lucene104HnswScalarQuantizedVectorsFormat());
    row(
        out,
        provider,
        "quantized_hnsw_params",
        new Lucene104HnswScalarQuantizedVectorsFormat(
            ScalarEncoding.SINGLE_BIT_QUERY_NIBBLE, 20, 50, 1, null, 7));
    row(out, provider, "bits", new HnswBitVectorsFormat());
    row(out, provider, "bits_params", new HnswBitVectorsFormat(20, 50));
    row(out, provider, "simpletext", new SimpleTextKnnVectorsFormat());
    row(out, provider, "asserting", new AssertingKnnVectorsFormat());
  }
}
