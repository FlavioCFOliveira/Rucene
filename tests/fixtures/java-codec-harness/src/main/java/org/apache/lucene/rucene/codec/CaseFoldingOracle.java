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

package org.apache.lucene.rucene.codec;

import java.io.IOException;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import org.apache.lucene.analysis.CharacterUtils;
import org.apache.lucene.util.UnicodeUtil;

/**
 * The Java side of the case-folding oracle (rmp #745), for Lucene 10.6 and later.
 *
 * <p>Prints, for {@code UnicodeUtil.foldCase} ({@code fold}) and {@code
 * CharacterUtils.toLowerCase(char[], int, int)} ({@code lower}), one line {@code <name> <first>
 * <last> <delta>} (in hexadecimal, the delta in decimal) for each run of consecutive code points,
 * from 0 to 0x10FFFF, that the function moves by the same distance. Then, for each line of the file
 * {@code args[0]}, the UTF-16 units of a string as four hexadecimal digits each, one line {@code
 * string <toLowerCase> <simpleCaseFold>} in the same form.
 */
public final class CaseFoldingOracle {

  private CaseFoldingOracle() {}

  private static int lower(int codePoint) {
    char[] units = Character.toChars(codePoint);
    CharacterUtils.toLowerCase(units, 0, units.length);
    return Character.codePointAt(units, 0);
  }

  private static void runs(
      String name, java.util.function.IntUnaryOperator function, PrintStream out) {
    int first = 0;
    int delta = function.applyAsInt(0);
    for (int c = 1; c <= Character.MAX_CODE_POINT; c++) {
      int d = function.applyAsInt(c) - c;
      if (d != delta) {
        out.println(
            name + " " + Integer.toHexString(first) + " " + Integer.toHexString(c - 1) + " " + delta);
        first = c;
        delta = d;
      }
    }
    out.println(
        name
            + " "
            + Integer.toHexString(first)
            + " "
            + Integer.toHexString(Character.MAX_CODE_POINT)
            + " "
            + delta);
  }

  private static String hex(char[] units) {
    StringBuilder b = new StringBuilder();
    for (char u : units) {
      b.append(String.format("%04x", (int) u));
    }
    return b.toString();
  }

  public static void main(String[] args) throws IOException {
    PrintStream out = new PrintStream(System.out, false, StandardCharsets.UTF_8);
    runs("fold", UnicodeUtil::foldCase, out);
    runs("lower", CaseFoldingOracle::lower, out);
    for (String line : Files.readAllLines(Path.of(args[0]))) {
      char[] lower = new char[line.length() / 4];
      for (int i = 0; i < lower.length; i++) {
        lower[i] = (char) Integer.parseInt(line.substring(4 * i, 4 * i + 4), 16);
      }
      char[] fold = lower.clone();
      CharacterUtils.toLowerCase(lower, 0, lower.length);
      CharacterUtils.simpleCaseFold(fold, 0, fold.length);
      out.println("string " + hex(lower) + " " + hex(fold));
    }
    out.flush();
  }
}
