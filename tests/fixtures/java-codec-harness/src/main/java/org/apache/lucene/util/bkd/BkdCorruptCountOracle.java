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
package org.apache.lucene.util.bkd;

import java.io.EOFException;
import java.io.IOException;
import java.nio.file.Path;
import java.nio.file.Paths;
import org.apache.lucene.index.PointValues;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.Directory;
import org.apache.lucene.store.IOContext;
import org.apache.lucene.store.IndexInput;
import org.apache.lucene.store.IndexOutput;
import org.apache.lucene.store.MMapDirectory;
import org.apache.lucene.store.NIOFSDirectory;
import org.apache.lucene.util.IntsRef;

/**
 * Reads doc-id blocks with a count the block does not hold through the package-private {@link
 * DocIdsWriter}, and prints what each read gives.
 *
 * <p>Usage: {@code BkdCorruptCountOracle <dir>}. Every block is one encoding byte followed by
 * {@link #PAYLOAD} bytes, byte {@code i} being {@code (i * 7) & 0x7F}. One line per read: {@code
 * <directory> <bpv> v<version> <count> <array|visitor> <outcome>}, the outcome being {@code ok
 * <hash of the doc ids>} or the class and message of the exception, the class alone for an {@code
 * EOFException}.
 */
public final class BkdCorruptCountOracle {

  private BkdCorruptCountOracle() {}

  private static final int MAX_POINTS = 32;
  private static final int PAYLOAD = 2100;
  private static final int[] COUNTS = {-1, -2, 0, 31, 32, 33, 48, 64, 65, 100, 600, 5000};
  private static final int[][] ENCODINGS = {
    {-2, 10}, {0, 10}, {16, 10}, {21, 10}, {24, 9}, {24, 10}, {32, 10}
  };

  public static void main(String[] args) throws IOException {
    Path root = Paths.get(args[0]);
    run("mmap", new MMapDirectory(root.resolve("mmap")));
    run("niofs", new NIOFSDirectory(root.resolve("niofs")));
    run("buffers", new ByteBuffersDirectory());
  }

  private static void run(String name, Directory dir) throws IOException {
    try (dir) {
      for (int[] encoding : ENCODINGS) {
        String file = "b" + (encoding[0] & 0xFF) + "_" + encoding[1];
        try (IndexOutput out = dir.createOutput(file, IOContext.DEFAULT)) {
          out.writeByte((byte) encoding[0]);
          for (int i = 0; i < PAYLOAD; i++) {
            out.writeByte((byte) ((i * 7) & 0x7F));
          }
        }
        for (int count : COUNTS) {
          for (boolean visit : new boolean[] {false, true}) {
            String outcome;
            try (IndexInput in = dir.openInput(file, IOContext.DEFAULT)) {
              outcome = read(in, encoding[1], count, visit);
            }
            System.out.println(
                name + " " + encoding[0] + " v" + encoding[1] + " " + count
                    + (visit ? " visitor " : " array ") + outcome);
          }
        }
      }
    }
  }

  private static String read(IndexInput in, int version, int count, boolean visit) {
    DocIdsWriter reader = new DocIdsWriter(MAX_POINTS, version);
    int[] docIds = new int[MAX_POINTS];
    int[] hash = {1};
    try {
      if (visit) {
        reader.readInts(in, count, new HashingVisitor(hash), docIds);
      } else {
        reader.readInts(in, count, docIds);
        for (int doc : docIds) {
          hash[0] = 31 * hash[0] + doc;
        }
      }
      return "ok " + hash[0];
    } catch (EOFException e) {
      return e.getClass().getName();
    } catch (Exception e) {
      return e.getClass().getName() + ": " + e.getMessage();
    }
  }

  private record HashingVisitor(int[] hash) implements PointValues.IntersectVisitor {
    @Override
    public void visit(int docID) {
      hash[0] = 31 * hash[0] + docID;
    }

    @Override
    public void visit(int docID, byte[] packedValue) {
      visit(docID);
    }

    @Override
    public void visit(IntsRef ref) {
      for (int i = 0; i < ref.length; i++) {
        visit(ref.ints[ref.offset + i]);
      }
    }

    @Override
    public PointValues.Relation compare(byte[] minPackedValue, byte[] maxPackedValue) {
      return PointValues.Relation.CELL_CROSSES_QUERY;
    }
  }
}
