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
import java.nio.charset.StandardCharsets;
import org.apache.lucene.document.Document;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.LeafReaderContext;
import org.apache.lucene.index.LogDocMergePolicy;
import org.apache.lucene.index.SerialMergeScheduler;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.FilterDirectory;

/**
 * The exceptions of {@code StandardDirectoryReader.doClose()} ({@code
 * StandardDirectoryReader.java:549-571}): those of the sub-readers, then that of the writer's
 * deleter, each later one suppressed into the first. The Rust side is {@code
 * tests/directory_reader_close_failures.rs}, which prints the same lines.
 *
 * <p>A near-real-time reader of two segments is the last user of both: the writer has merged them
 * away. Closing it closes each segment reader, whose closed listener throws when {@code listeners},
 * then deletes their files, which the directory refuses when {@code deletes}. With {@code
 * writerClosed} the writer is closed first, so its deleter throws {@code AlreadyClosedException},
 * which {@code doClose} swallows.
 */
public class DirectoryReaderCloseFailuresOracle {

  static final class RefusingDirectory extends FilterDirectory {
    volatile boolean refuses;

    RefusingDirectory() {
      super(new ByteBuffersDirectory());
    }

    @Override
    public void deleteFile(String name) throws IOException {
      if (refuses) {
        throw new IOException("delete refused");
      }
      super.deleteFile(name);
    }
  }

  static void close(boolean listeners, boolean deletes, boolean writerClosed, PrintStream out)
      throws IOException {
    out.println(
        "case listeners=" + listeners + " deletes=" + deletes + " writerClosed=" + writerClosed);
    RefusingDirectory dir = new RefusingDirectory();
    IndexWriterConfig config = new IndexWriterConfig(null);
    config.setMergeScheduler(new SerialMergeScheduler());
    config.setMergePolicy(new LogDocMergePolicy());
    IndexWriter writer = new IndexWriter(dir, config);
    for (int segment = 0; segment < 2; segment++) {
      writer.addDocument(new Document());
      writer.flush();
    }
    DirectoryReader reader = DirectoryReader.open(writer);
    out.println("segments " + reader.leaves().size());
    for (LeafReaderContext leaf : reader.leaves()) {
      int ord = leaf.ord;
      leaf.reader()
          .getReaderCacheHelper()
          .addClosedListener(
              key -> {
                out.println("closed " + ord);
                if (listeners) {
                  throw new IOException("listener " + ord);
                }
              });
    }
    writer.forceMerge(1);
    writer.commit();
    if (writerClosed) {
      writer.close();
    }

    dir.refuses = deletes;
    try {
      reader.close();
      out.println("close completed");
    } catch (IOException e) {
      out.println("close threw " + e);
      for (Throwable suppressed : e.getSuppressed()) {
        out.println("  suppressed " + suppressed);
      }
    }
    out.println("refCount " + reader.getRefCount());
    dir.refuses = false;
    writer.close();
  }

  public static void main(String[] args) throws IOException {
    PrintStream out =
        new PrintStream(new FileOutputStream(FileDescriptor.out), false, StandardCharsets.UTF_8);
    for (boolean writerClosed : new boolean[] {false, true}) {
      for (boolean listeners : new boolean[] {false, true}) {
        for (boolean deletes : new boolean[] {false, true}) {
          close(listeners, deletes, writerClosed, out);
        }
      }
    }
    out.flush();
  }
}
