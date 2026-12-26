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
import java.util.HashMap;
import java.util.Map;
import org.apache.lucene.analysis.CharFilterFactory;
import org.apache.lucene.analysis.TokenFilterFactory;
import org.apache.lucene.analysis.TokenizerFactory;
import org.apache.lucene.search.DocIdSetIterator;
import org.apache.lucene.store.FSDirectory;
import org.apache.lucene.util.CommandLineUtil;
import org.apache.lucene.util.NotDocIdSet;
import org.apache.lucene.util.RoaringDocIdSet;

/**
 * The Java side of {@code tests/java_contracts_oracle.rs} and {@code
 * crates/rucene-analysis-common/tests/factory_arguments_oracle.rs}, on Lucene 10.6.1:
 *
 * <ul>
 *   <li>{@code sets}: the iterator of an empty {@code RoaringDocIdSet}, and of a {@code
 *       NotDocIdSet} over it;
 *   <li>{@code directories <path> <name>...}: what {@code CommandLineUtil.newFSDirectory} throws;
 *   <li>{@code names <kind>}: the available factories of a kind, sorted;
 *   <li>{@code factories <file>}: each line {@code kind TAB name (TAB key TAB value)*} creates a
 *       factory from a {@code HashMap} filled in that order, and prints what it throws.
 * </ul>
 */
public class JavaContractsOracle {
  static String describe(Throwable t) {
    return t == null
        ? "-"
        : t.getClass().getName() + ": " + String.valueOf(t.getMessage()).replace("\n", "\\n");
  }

  static void sets() throws Exception {
    RoaringDocIdSet empty = new RoaringDocIdSet.Builder(10).build();
    System.out.println("empty " + (empty.iterator() == null));
    for (int target : new int[] {-1, 0, 5}) {
      DocIdSetIterator it = new NotDocIdSet(10, empty).iterator();
      System.out.print("not " + (it == null) + " " + it.docID() + " ");
      try {
        System.out.println(target < 0 ? it.nextDoc() : it.advance(target));
      } catch (RuntimeException e) {
        System.out.println(e.getClass().getName());
      }
    }
  }

  static void create(String kind, String name, Map<String, String> args) {
    switch (kind) {
      case "tokenizer" -> TokenizerFactory.forName(name, args);
      case "filter" -> TokenFilterFactory.forName(name, args);
      default -> CharFilterFactory.forName(name, args);
    }
  }

  public static void main(String[] args) throws Exception {
    switch (args[0]) {
      case "sets" -> sets();
      case "directories" -> {
        for (int i = 2; i < args.length; i++) {
          try (FSDirectory dir = CommandLineUtil.newFSDirectory(args[i], Path.of(args[1]))) {
            System.out.println("OK");
          } catch (RuntimeException e) {
            System.out.println(describe(e) + " <- " + describe(e.getCause()));
          }
        }
      }
      case "names" -> {
        (args[1].equals("tokenizer")
                ? TokenizerFactory.availableTokenizers()
                : args[1].equals("filter")
                    ? TokenFilterFactory.availableTokenFilters()
                    : CharFilterFactory.availableCharFilters())
            .stream().sorted().forEach(System.out::println);
      }
      case "factories" -> {
        for (String line : Files.readAllLines(Path.of(args[1]))) {
          String[] f = line.split("\t", -1);
          Map<String, String> map = new HashMap<>();
          for (int i = 2; i + 1 < f.length; i += 2) {
            map.put(f[i], f[i + 1]);
          }
          try {
            create(f[0], f[1], map);
            System.out.println("OK " + map);
          } catch (Throwable e) {
            System.out.println(describe(e));
          }
        }
      }
      default -> throw new IllegalArgumentException(args[0]);
    }
  }
}
