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
import java.util.List;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import java.util.regex.PatternSyntaxException;

/**
 * The Java side of {@code src/analysis/java_regex/jdk_oracle.rs}: runs {@code java.util.regex} over
 * the cases of a file and prints what it answers, one line per case.
 *
 * <p>A case is {@code <flags> TAB <pattern> TAB <input>}, the strings as four hexadecimal digits per
 * UTF-16 unit. The first line of the output is the JDK's feature version. The answer of a case is
 * {@code ERR|<exception class>|<message>} when {@code Pattern.compile} throws, {@code SLOW} when the
 * match reads more than {@link #MAX_READS} characters, {@code THROW|<exception class>} when it throws,
 * and else the results, separated by {@code |},
 * of
 *
 * <ul>
 *   <li>{@code groupCount()};
 *   <li>up to {@link #MAX_FINDS} calls of {@code find()}, each with the bounds of its groups, up to
 *       the first that fails, and the call after that one;
 *   <li>{@code matches()} on a new matcher, and the {@code find()} after it;
 *   <li>{@code split(input, limit)} for the limits 0, -1 and 2;
 *   <li>{@code replaceAll("<$0>")}, and with a group {@code replaceAll("$1")}.
 * </ul>
 */
public class JavaRegexOracle {
  /** The number of characters a case may read. */
  static final long MAX_READS = 50_000;

  /** The number of matches listed. */
  static final int MAX_FINDS = 40;

  /** Thrown by {@link Counted#charAt} past {@link #MAX_READS}. */
  static class TooSlow extends RuntimeException {}

  /** A string that counts the characters read. */
  record Counted(String text, long[] reads) implements CharSequence {
    @Override
    public char charAt(int index) {
      if (++reads[0] > MAX_READS) {
        throw new TooSlow();
      }
      return text.charAt(index);
    }

    @Override
    public int length() {
      return text.length();
    }

    @Override
    public CharSequence subSequence(int start, int end) {
      return text.subSequence(start, end);
    }

    @Override
    public String toString() {
      return text;
    }
  }

  static String parse(String hex) {
    StringBuilder b = new StringBuilder();
    for (int i = 0; i < hex.length(); i += 4) {
      b.append((char) Integer.parseInt(hex, i, i + 4, 16));
    }
    return b.toString();
  }

  static String hex(String s) {
    StringBuilder b = new StringBuilder();
    for (int i = 0; i < s.length(); i++) {
      b.append(String.format("%04x", (int) s.charAt(i)));
    }
    return b.toString();
  }

  static void groups(StringBuilder out, Matcher m, boolean matched) {
    if (!matched) {
      out.append('-');
      return;
    }
    for (int g = 0; g <= m.groupCount(); g++) {
      out.append(g == 0 ? "" : ";").append(m.start(g)).append(',').append(m.end(g));
    }
  }

  static String run(int flags, String regex, String text) {
    Pattern p;
    try {
      p = Pattern.compile(regex, flags);
    } catch (PatternSyntaxException e) {
      return "ERR|" + e.getClass().getName() + "|" + hex(e.getMessage());
    } catch (RuntimeException | Error e) {
      return "ERR|" + e.getClass().getName() + "|" + hex(String.valueOf(e.getMessage()));
    }
    Counted input = new Counted(text, new long[1]);
    StringBuilder out = new StringBuilder("OK|");
    try {
      Matcher m = p.matcher(input);
      out.append(m.groupCount()).append('|');
      boolean found = true;
      for (int i = 0; found && i < MAX_FINDS; i++) {
        found = m.find();
        groups(out, m, found);
        out.append(' ');
      }
      groups(out, m, m.find());
      out.append('|');
      m = p.matcher(input);
      groups(out, m, m.matches());
      out.append(' ');
      groups(out, m, m.find());
      for (int limit : new int[] {0, -1, 2}) {
        out.append('|');
        for (String s : p.split(input, limit)) {
          out.append(hex(s)).append(',');
        }
      }
      out.append('|').append(hex(p.matcher(input).replaceAll("<$0>")));
      if (m.groupCount() > 0) {
        out.append('|').append(hex(p.matcher(input).replaceAll("$1")));
      }
    } catch (TooSlow | StackOverflowError e) {
      return "SLOW";
    } catch (RuntimeException e) {
      return "THROW|" + e.getClass().getName();
    }
    return out.toString();
  }

  public static void main(String[] args) throws Exception {
    List<String> cases = Files.readAllLines(Path.of(args[0]));
    StringBuilder out = new StringBuilder();
    out.append(Runtime.version().feature()).append('\n');
    for (String line : cases) {
      String[] f = line.split("\t", -1);
      out.append(run(Integer.parseInt(f[0]), parse(f[1]), parse(f[2]))).append('\n');
    }
    System.out.print(out);
  }
}
