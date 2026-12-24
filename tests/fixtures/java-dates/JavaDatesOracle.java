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
import java.text.DecimalFormat;
import java.text.DecimalFormatSymbols;
import java.text.NumberFormat;
import java.text.ParsePosition;
import java.text.SimpleDateFormat;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Calendar;
import java.util.Date;
import java.util.GregorianCalendar;
import java.util.List;
import java.util.Locale;
import java.util.TimeZone;

/**
 * The Java side of {@code crates/rucene-queryparser/tests/simple_date_format_jdk_oracle.rs}: runs
 * {@code java.text} over the cases of a file and prints one answer per line, after the JDK's feature
 * version. The fields of a case are separated by TAB, its strings escaped as {@link #escape} does:
 *
 * <ul>
 *   <li>{@code R locale zone pattern millis}: {@code format} of the instant, then what a lenient and
 *       a strict format parse from that text;
 *   <li>{@code P locale zone lenient pattern text}: {@code parse(text, new ParsePosition(0))};
 *   <li>{@code W locale zone millis}: {@code getWeekYear()} of the locale's calendar;
 *   <li>{@code S locale zone week-year week day lenient}: {@code setWeekDate}, then the instant;
 *   <li>{@code D pattern}: {@code DecimalFormat.toPattern()};
 *   <li>{@code C locale zone pattern millis other}: {@code format} after {@code setCalendar} of a
 *       Gregorian calendar, {@code setNumberFormat} of the integer format of {@code other} and
 *       {@code set2DigitYearStart} of the instant, then what that format parses from the text.
 * </ul>
 */
public class JavaDatesOracle {
  static String escape(String s) {
    StringBuilder b = new StringBuilder();
    for (char c : s.toCharArray()) {
      b.append(c >= 0x20 && c <= 0x7e && c != '\\' ? "" + c : String.format("\\u%04x", (int) c));
    }
    return b.toString();
  }

  static String unescape(String s) {
    StringBuilder b = new StringBuilder();
    for (int i = 0; i < s.length(); i++) {
      if (s.charAt(i) == '\\') {
        b.append((char) Integer.parseInt(s, i + 2, i + 6, 16));
        i += 5;
      } else {
        b.append(s.charAt(i));
      }
    }
    return b.toString();
  }

  static SimpleDateFormat format(String locale, String zone, String pattern) {
    SimpleDateFormat f = new SimpleDateFormat(pattern, Locale.forLanguageTag(locale));
    f.setTimeZone(TimeZone.getTimeZone(zone));
    return f;
  }

  static String parse(SimpleDateFormat f, String text) {
    ParsePosition pos = new ParsePosition(0);
    String date;
    try {
      Date d = f.parse(text, pos);
      date = d == null ? "null" : "" + d.getTime();
    } catch (RuntimeException e) {
      date = e.getClass().getName();
    }
    return pos.getIndex() + "," + pos.getErrorIndex() + "," + date + "," + f.getTimeZone().getID();
  }

  static String run(String[] f) {
    switch (f[0]) {
      case "R" -> {
        String pattern = unescape(f[3]);
        String text = f[5];
        SimpleDateFormat strict = format(f[1], f[2], pattern);
        strict.setLenient(false);
        return escape(text) + "|" + parse(format(f[1], f[2], pattern), text) + "|" + parse(strict, text);
      }
      case "P" -> {
        SimpleDateFormat s = format(f[1], f[2], unescape(f[4]));
        s.setLenient(Boolean.parseBoolean(f[3]));
        return parse(s, unescape(f[5]));
      }
      case "W" -> {
        Calendar c = Calendar.getInstance(TimeZone.getTimeZone(f[2]), Locale.forLanguageTag(f[1]));
        c.setTimeInMillis(Long.parseLong(f[3]));
        return "" + c.getWeekYear();
      }
      case "S" -> {
        Calendar c = Calendar.getInstance(TimeZone.getTimeZone(f[2]), Locale.forLanguageTag(f[1]));
        c.setTimeInMillis(0);
        c.setLenient(Boolean.parseBoolean(f[6]));
        c.setWeekDate(Integer.parseInt(f[3]), Integer.parseInt(f[4]), Integer.parseInt(f[5]));
        return "" + c.getTimeInMillis();
      }
      case "D" -> {
        return escape(
            new DecimalFormat(unescape(f[1]), DecimalFormatSymbols.getInstance(Locale.US)).toPattern());
      }
      case "C" -> {
        SimpleDateFormat s = format(f[1], f[2], unescape(f[3]));
        Locale locale = Locale.forLanguageTag(f[1]);
        s.setCalendar(new GregorianCalendar(TimeZone.getTimeZone(f[2]), locale));
        s.setNumberFormat(NumberFormat.getIntegerInstance(Locale.forLanguageTag(f[5])));
        s.set2DigitYearStart(new Date(Long.parseLong(f[4])));
        String text = s.format(new Date(Long.parseLong(f[4])));
        return escape(text) + "|" + s.get2DigitYearStart().getTime() + "|" + parse(s, text);
      }
      default -> throw new IllegalArgumentException(f[0]);
    }
  }

  public static void main(String[] args) throws Exception {
    StringBuilder out = new StringBuilder();
    out.append(Runtime.version().feature()).append('\n');
    List<String[]> cases = new ArrayList<>();
    for (String line : Files.readAllLines(Path.of(args[0]))) {
      String[] f = line.split("\t", -1);
      if (f[0].equals("R")) {
        // Every text is formatted before the first parse: a parse loads DateFormatSymbols'
        // zone strings, after which the same JVM may print other names for a zone.
        f = Arrays.copyOf(f, 6);
        f[5] = format(f[1], f[2], unescape(f[3])).format(new Date(Long.parseLong(f[4])));
      }
      cases.add(f);
    }
    for (String[] f : cases) {
      String answer;
      try {
        answer = run(f);
      } catch (RuntimeException e) {
        answer = "ERR " + e.getClass().getName();
      }
      out.append(answer).append('\n');
    }
    System.out.print(out);
  }
}
