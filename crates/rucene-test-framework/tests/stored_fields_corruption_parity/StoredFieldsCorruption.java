import java.io.EOFException;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import org.apache.lucene.codecs.StoredFieldsReader;
import org.apache.lucene.codecs.lucene104.Lucene104Codec;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.StoredField;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.FieldInfo;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.SegmentReader;
import org.apache.lucene.index.StoredFieldVisitor;
import org.apache.lucene.index.StoredFields;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.FSDirectory;
import org.apache.lucene.store.IOContext;
import org.apache.lucene.store.IndexOutput;

/** The Lucene side of stored_fields_corruption_parity.rs, which documents it. */
public class StoredFieldsCorruption {

  static final byte[][] VALUES = {
    {(byte) 0xFB, (byte) 0xFF, (byte) 0xFF, (byte) 0xFF, 0x0F}, // -5
    {(byte) 0xFF, (byte) 0xFF, (byte) 0xFF, (byte) 0xFF, 0x0F}, // -1
    {(byte) 0x80, (byte) 0x80, (byte) 0x80, (byte) 0x80, 0x08}, // Integer.MIN_VALUE
    {0},
    {1},
    {0x7F},
  };

  public static void main(String[] args) throws Exception {
    Path root = Path.of(args[0]);
    for (Lucene104Codec.Mode mode : Lucene104Codec.Mode.values()) {
      for (String shape : new String[] {"one", "many", "big", "sliced"}) {
        String name = mode + "-" + shape;
        write(root.resolve(name), mode, shape);
        read(root.resolve(name), name, shape);
      }
    }
  }

  static void write(Path path, Lucene104Codec.Mode mode, String shape) throws IOException {
    IndexWriterConfig config =
        new IndexWriterConfig().setCodec(new Lucene104Codec(mode)).setUseCompoundFile(false);
    int large = mode == Lucene104Codec.Mode.BEST_SPEED ? 200_000 : 1_000_000;
    try (Directory dir = FSDirectory.open(path);
        IndexWriter w = new IndexWriter(dir, config)) {
      int docs =
          switch (shape) {
            case "many" -> 40;
            case "sliced" -> 3;
            default -> 1;
          };
      for (int i = 0; i < docs; i++) {
        Document d = new Document();
        d.add(new StoredField("s", "value " + i));
        d.add(new StoredField("i", i * 1000));
        d.add(new StoredField("l", i * 86_400_000L));
        d.add(new StoredField("f", i / 3f));
        d.add(new StoredField("d", i * 1.5));
        d.add(new StoredField("b", new byte[] {(byte) i, 2, 3}));
        if (shape.equals("big") || shape.equals("sliced") && i == docs - 1) {
          d.add(new StoredField("large", "x".repeat(large)));
          d.add(new StoredField("after", i));
        }
        w.addDocument(d);
      }
    }
  }

  static void read(Path path, String name, String shape) throws IOException {
    boolean large = shape.equals("big") || shape.equals("sliced");
    try (Directory dir = FSDirectory.open(path);
        ByteBuffersDirectory copy = new ByteBuffersDirectory()) {
      String fdt = null;
      for (String file : dir.listAll()) {
        if (file.endsWith(".fdt")) {
          fdt = file;
        }
        if (file.equals("write.lock") == false) {
          copy.copyFrom(dir, file, file, IOContext.DEFAULT);
        }
      }
      byte[] good = Files.readAllBytes(path.resolve(fdt));
      // the header is 4 magic + 1 + 28 name + 4 version + 16 id + 1 suffix length
      int start = 54;
      int end = good.length - 16;
      int step = Math.max(1, (end - start) / (large ? 20 : 60));
      for (int at = start; at < end; at += at < start + (large ? 14 : 70) ? 1 : step) {
        for (int v = 0; v < VALUES.length; v++) {
          byte[] bad = good.clone();
          byte[] value = VALUES[v];
          System.arraycopy(value, 0, bad, at, Math.min(value.length, end - at));
          copy.deleteFile(fdt);
          try (IndexOutput out = copy.createOutput(fdt, IOContext.DEFAULT)) {
            out.writeBytes(bad, bad.length);
          }
          visit(copy, name + " " + at + " " + v);
        }
      }
    }
  }

  static void visit(Directory dir, String variant) throws IOException {
    try (DirectoryReader reader = DirectoryReader.open(dir)) {
      SegmentReader leaf = (SegmentReader) reader.leaves().get(0).reader();
      StoredFields fields = leaf.storedFields();
      StoredFieldsReader merge = leaf.getFieldsReader().getMergeInstance();
      int last = leaf.maxDoc() - 1;
      for (int doc : last == 0 ? new int[] {0} : new int[] {0, last}) {
        for (int stopAfter : new int[] {1, 100}) {
          for (boolean merging : new boolean[] {false, true}) {
            Dump dump = new Dump(stopAfter);
            String outcome;
            try {
              if (merging) {
                merge.document(doc, dump);
              } else {
                fields.document(doc, dump);
              }
              outcome = "ok";
            } catch (OutOfMemoryError e) {
              outcome = "OutOfMemoryError";
            } catch (Throwable t) {
              outcome = describe(t);
            }
            System.out.println(
                variant
                    + (merging ? " merge " : " read ")
                    + doc
                    + " "
                    + stopAfter
                    + ":"
                    + dump.out
                    + " "
                    + outcome);
          }
        }
      }
    }
  }

  /** The message only of the checked exceptions that Lucene words itself. */
  static String describe(Throwable t) {
    String text = t.getClass().getName();
    if (t instanceof IOException && t instanceof EOFException == false) {
      text += ": " + t.getMessage().replaceAll(" \\(resource=.*", "");
    }
    return text;
  }

  static class Dump extends StoredFieldVisitor {
    final StringBuilder out = new StringBuilder();
    final int stopAfter;
    int count;

    Dump(int stopAfter) {
      this.stopAfter = stopAfter;
    }

    private void add(FieldInfo info, String type, int hash) {
      count++;
      out.append(' ').append(info.name).append(type).append(hash);
    }

    @Override
    public Status needsField(FieldInfo info) {
      return count >= stopAfter ? Status.STOP : Status.YES;
    }

    @Override
    public void binaryField(FieldInfo info, byte[] value) {
      add(info, "=b", Arrays.hashCode(value));
    }

    @Override
    public void stringField(FieldInfo info, String value) {
      add(info, "=s", value.hashCode());
    }

    @Override
    public void intField(FieldInfo info, int value) {
      add(info, "=i", value);
    }

    @Override
    public void longField(FieldInfo info, long value) {
      add(info, "=l", Long.hashCode(value));
    }

    @Override
    public void floatField(FieldInfo info, float value) {
      add(info, "=f", Float.floatToRawIntBits(value));
    }

    @Override
    public void doubleField(FieldInfo info, double value) {
      add(info, "=d", Long.hashCode(Double.doubleToRawLongBits(value)));
    }
  }
}
