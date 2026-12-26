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
import java.util.Map;
import java.util.TreeMap;
import org.apache.lucene.codecs.Codec;
import org.apache.lucene.codecs.FilterCodec;
import org.apache.lucene.codecs.StoredFieldsFormat;
import org.apache.lucene.codecs.StoredFieldsReader;
import org.apache.lucene.codecs.StoredFieldsWriter;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.StoredField;
import org.apache.lucene.index.ConcurrentMergeScheduler;
import org.apache.lucene.index.FieldInfos;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.LogDocMergePolicy;
import org.apache.lucene.index.SegmentInfo;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.IOContext;
import org.apache.lucene.util.InfoStream;

/**
 * Counts what {@code forceMerge(1)} throws over a merge thread that fails, 2,000 times as is and 5
 * times with 200 ms between the end of the merge and the tragedy. For {@code
 * core_thread_uncaught.rs} of the test framework. Run:
 *
 * <pre>java -cp lucene-core-10.6.1.jar ForceMergeFailureOracle.java</pre>
 */
public class ForceMergeFailureOracle {
  static String run(long delayMs) throws Exception {
    Codec base = Codec.getDefault();
    Codec codec = new FilterCodec(base.getName(), base) {
      @Override public StoredFieldsFormat storedFieldsFormat() {
        StoredFieldsFormat in = base.storedFieldsFormat();
        return new StoredFieldsFormat() {
          @Override public StoredFieldsReader fieldsReader(Directory d, SegmentInfo si, FieldInfos fn, IOContext c) throws IOException { return in.fieldsReader(d, si, fn, c); }
          @Override public StoredFieldsWriter fieldsWriter(Directory d, SegmentInfo si, IOContext c) throws IOException {
            if (c.context() == IOContext.Context.MERGE) throw new IllegalStateException("boom");
            return in.fieldsWriter(d, si, c);
          }
        };
      }
    };
    IndexWriterConfig iwc = new IndexWriterConfig(null).setCodec(codec).setMergePolicy(new LogDocMergePolicy())
        .setMergeScheduler(new ConcurrentMergeScheduler());
    iwc.setInfoStream(new InfoStream() {
      @Override public void message(String c, String m) {
        if (delayMs > 0 && c.equals("IW") && m.startsWith("hit tragic")) {
          try { Thread.sleep(delayMs); } catch (InterruptedException e) { throw new RuntimeException(e); }
        }
      }
      @Override public boolean isEnabled(String c) { return c.equals("IW"); }
      @Override public void close() {}
    });
    IndexWriter w = new IndexWriter(new ByteBuffersDirectory(), iwc);
    for (int i = 0; i < 2; i++) {
      Document d = new Document(); d.add(new StoredField("f", "v" + i)); w.addDocument(d); w.commit();
    }
    String r;
    try { w.forceMerge(1); r = "no exception"; }
    catch (Throwable t) { r = t.getClass().getName() + ": " + t.getMessage() + " cause=" + t.getCause(); }
    try { w.close(); } catch (Throwable t) { }
    return r;
  }
  public static void main(String[] a) throws Exception {
    Thread.setDefaultUncaughtExceptionHandler((t, e) -> {});
    for (long d : new long[] {0, 200}) {
      Map<String, Integer> m = new TreeMap<>();
      for (int i = 0; i < (d == 0 ? 2000 : 5); i++) m.merge(run(d), 1, Integer::sum);
      System.out.println("delay=" + d + "ms " + m);
    }
  }
}
