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
package org.apache.lucene.store;

import java.io.EOFException;
import java.io.IOException;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.zip.CRC32;

/**
 * Bulk reads whose range is inside or outside the destination array, over every kind of {@link
 * IndexInput} of the store, and the same ranges given to the package-private {@link
 * BufferedChecksum}.
 *
 * <p>Usage: {@code StoreRangeOracle <dir>}. The file read has {@link #FILE_LENGTH} bytes, byte
 * {@code i} being {@code (byte) (i * 31 + 7)}. One line per read: {@code <input> <method> <start>
 * <array length> <offset> <length> <outcome> <file pointer> <hash of the array>}, and the checksum
 * for the checksum input. The outcome is {@code ok}, or the class and message of the exception, the
 * class alone for an {@code EOFException}.
 */
public final class StoreRangeOracle {

  private StoreRangeOracle() {}

  private static final int FILE_LENGTH = 5003;
  private static final int[] STARTS = {0, 1, 1021, 4099};

  /** Array length, offset, length. */
  private static final int[][] RANGES = {
    {8, 0, 8}, {8, 2, 6}, {600, 0, 600}, {8, 0, 9}, {8, 8, 1}, {8, 9, 0}, {8, 3, 8}, {8, 13, 2},
    {8, 0, 2000}, {400, 0, 401}, {400, 7, 600}, {5000, 0, 5000}
  };

  private interface Body {
    void run() throws IOException;
  }

  private static String outcome(Body body) {
    try {
      body.run();
      return "ok";
    } catch (EOFException e) {
      return e.getClass().getName();
    } catch (Exception e) {
      return e.getClass().getName() + ": " + e.getMessage();
    }
  }

  public static void main(String[] args) throws IOException {
    Path root = Paths.get(args[0]);
    run("mmap", new MMapDirectory(root.resolve("mmap")));
    run("niofs", new NIOFSDirectory(root.resolve("niofs")));
    run("buffers", new ByteBuffersDirectory());
    checksum();
  }

  private static IndexInput open(Directory dir, String kind) throws IOException {
    return switch (kind) {
      case "input" -> dir.openInput("f", IOContext.DEFAULT);
      case "clone" -> dir.openInput("f", IOContext.DEFAULT).clone();
      case "slice" -> dir.openInput("f", IOContext.DEFAULT).slice("s", 3, FILE_LENGTH - 5);
      case "wrap" ->
          BufferedIndexInput.wrap("w", dir.openInput("f", IOContext.DEFAULT), 3, FILE_LENGTH - 5);
      case "filter" -> new FilterIndexInput("filter", dir.openInput("f", IOContext.DEFAULT)) {};
      case "checksum" -> dir.openChecksumInput("f");
      default -> throw new IllegalArgumentException(kind);
    };
  }

  private static void run(String name, Directory dir) throws IOException {
    try (dir) {
      try (IndexOutput out = dir.createOutput("f", IOContext.DEFAULT)) {
        for (int i = 0; i < FILE_LENGTH; i++) {
          out.writeByte((byte) (i * 31 + 7));
        }
      }
      for (String kind :
          new String[] {"input", "clone", "slice", "wrap", "filter", "checksum"}) {
        for (int start : STARTS) {
          for (int[] range : RANGES) {
            for (String method : new String[] {"ints", "longs", "floats"}) {
              read(name + "-" + kind, open(dir, kind), method, start, range);
            }
          }
        }
      }
    }
  }

  private static void read(String input, IndexInput in, String method, int start, int[] range)
      throws IOException {
    int offset = range[1];
    int length = range[2];
    in.seek(start);
    int hash = 1;
    String outcome;
    switch (method) {
      case "ints" -> {
        int[] dst = new int[range[0]];
        outcome = outcome(() -> in.readInts(dst, offset, length));
        for (int v : dst) {
          hash = 31 * hash + v;
        }
      }
      case "longs" -> {
        long[] dst = new long[range[0]];
        outcome = outcome(() -> in.readLongs(dst, offset, length));
        for (long v : dst) {
          hash = 31 * hash + Long.hashCode(v);
        }
      }
      default -> {
        float[] dst = new float[range[0]];
        outcome = outcome(() -> in.readFloats(dst, offset, length));
        for (float v : dst) {
          hash = 31 * hash + Float.floatToRawIntBits(v);
        }
      }
    }
    System.out.println(
        String.join(
            " ",
            input,
            method,
            Integer.toString(start),
            Integer.toString(range[0]),
            Integer.toString(offset),
            Integer.toString(length),
            outcome,
            Long.toString(in.getFilePointer()),
            Integer.toString(hash),
            in instanceof ChecksumIndexInput c ? Long.toString(c.getChecksum()) : "-"));
  }

  /** Preloaded bytes, array length, offset, length. */
  private static final int[][] UPDATES = {
    {0, 10, 5, 5}, {0, 10, 5, 8}, {1020, 10, 5, 8}, {0, 10, 11, 0}, {0, 2000, 900, 1100},
    {0, 2000, 1000, 1500}, {3, 2000, 1000, 1500}
  };

  private static final int[][] LONG_UPDATES = {
    {0, 10, 5, 5}, {0, 10, 5, 8}, {3, 10, 5, 8}, {3, 10, 10, 1}, {3, 10, 11, 0}, {0, 10, 11, 0},
    {1020, 10, 5, 8}, {0, 300, 100, 201}, {8, 300, 100, 260}, {1023, 200, 0, 200}
  };

  private static void checksum() {
    for (int[] update : UPDATES) {
      BufferedChecksum checksum = preloaded(update[0]);
      byte[] bytes = new byte[update[1]];
      for (int i = 0; i < bytes.length; i++) {
        bytes[i] = (byte) (i * 31 + 7);
      }
      String outcome = outcome(() -> checksum.update(bytes, update[2], update[3]));
      print("bytes", update, outcome, checksum);
    }
    for (int[] update : LONG_UPDATES) {
      BufferedChecksum checksum = preloaded(update[0]);
      long[] longs = new long[update[1]];
      for (int i = 0; i < longs.length; i++) {
        longs[i] = i * 0x0102030405060708L;
      }
      String outcome = outcome(() -> checksum.updateLongs(longs, update[2], update[3]));
      print("longs", update, outcome, checksum);
    }
  }

  private static BufferedChecksum preloaded(int count) {
    BufferedChecksum checksum = new BufferedChecksum(new CRC32());
    for (int i = 0; i < count; i++) {
      checksum.update(i);
    }
    return checksum;
  }

  private static void print(
      String method, int[] update, String outcome, BufferedChecksum checksum) {
    System.out.println(
        "BufferedChecksum "
            + method
            + " "
            + update[0]
            + " "
            + update[1]
            + " "
            + update[2]
            + " "
            + update[3]
            + " "
            + outcome
            + " "
            + checksum.getValue());
  }
}
