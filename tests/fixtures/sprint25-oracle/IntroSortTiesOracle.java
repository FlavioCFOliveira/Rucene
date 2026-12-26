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

import java.nio.file.Files;
import java.nio.file.Path;
import org.apache.lucene.util.IntroSorter;

/**
 * The arrangement {@code IntroSorter} leaves when its comparator ties: every {@code sort_in} vector
 * of {@code src/util/selector_golden.txt} is sorted as pairs of (key, index in the input), comparing
 * the keys only, and the indices are printed as a {@code tie_out} line of the same file.
 *
 * <p>Usage: {@code java -cp lucene-core-10.6.1.jar IntroSortTiesOracle.java selector_golden.txt}.
 */
public class IntroSortTiesOracle {

  public static void main(String[] args) throws Exception {
    for (String line : Files.readAllLines(Path.of(args[0]))) {
      if (line.startsWith("sort_in ") == false) {
        continue;
      }
      String[] tokens = line.split(" ");
      String[] values = tokens[3].split(",");
      int[] keys = new int[values.length];
      int[] payloads = new int[values.length];
      for (int i = 0; i < values.length; i++) {
        keys[i] = Integer.parseInt(values[i]);
        payloads[i] = i;
      }
      new IntroSorter() {
        int pivot;

        @Override
        protected void setPivot(int i) {
          pivot = keys[i];
        }

        @Override
        protected int comparePivot(int j) {
          return Integer.compare(pivot, keys[j]);
        }

        @Override
        protected void swap(int i, int j) {
          int key = keys[i];
          keys[i] = keys[j];
          keys[j] = key;
          int payload = payloads[i];
          payloads[i] = payloads[j];
          payloads[j] = payload;
        }
      }.sort(0, keys.length);
      StringBuilder out = new StringBuilder("tie_out " + tokens[1] + " " + tokens[2] + " ");
      for (int i = 0; i < payloads.length; i++) {
        out.append(i == 0 ? "" : ",").append(payloads[i]);
      }
      System.out.println(out);
    }
  }
}
