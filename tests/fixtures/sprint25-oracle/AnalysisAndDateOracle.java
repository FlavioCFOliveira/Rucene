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
import java.io.PrintStream;
import java.io.Reader;
import java.io.StringReader;
import java.nio.charset.StandardCharsets;
import java.text.ParseException;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.Random;
import java.util.function.Supplier;
import org.apache.lucene.analysis.Tokenizer;
import org.apache.lucene.analysis.tokenattributes.BytesTermAttributeImpl;
import org.apache.lucene.analysis.tokenattributes.CharTermAttributeImpl;
import org.apache.lucene.analysis.tokenattributes.FlagsAttributeImpl;
import org.apache.lucene.analysis.tokenattributes.KeywordAttributeImpl;
import org.apache.lucene.analysis.tokenattributes.OffsetAttributeImpl;
import org.apache.lucene.analysis.tokenattributes.PackedTokenAttributeImpl;
import org.apache.lucene.analysis.tokenattributes.PayloadAttributeImpl;
import org.apache.lucene.analysis.tokenattributes.PositionIncrementAttributeImpl;
import org.apache.lucene.analysis.tokenattributes.PositionLengthAttributeImpl;
import org.apache.lucene.analysis.tokenattributes.SentenceAttributeImpl;
import org.apache.lucene.analysis.tokenattributes.TermFrequencyAttributeImpl;
import org.apache.lucene.analysis.tokenattributes.TypeAttributeImpl;
import org.apache.lucene.document.DateTools;
import org.apache.lucene.search.BoostAttributeImpl;
import org.apache.lucene.search.MaxNonCompetitiveBoostAttributeImpl;
import org.apache.lucene.util.AttributeImpl;
import org.apache.lucene.util.BytesRef;

/**
 * What {@code DateTools.stringToTime} reads (rmp #831), what {@code Tokenizer.close()} does when its
 * reader fails to close (rmp #833), what a closed {@code StringReader} answers (rmp #834), and what
 * {@code AttributeImpl.copyTo} does with a target of another class (rmp #836). The Rust side is
 * {@code tests/analysis_and_date_oracle.rs}, which prints the same lines.
 *
 * <p>Usage: {@code AnalysisAndDateOracle dates | close | reader | copy}.
 */
public class AnalysisAndDateOracle {

  private static final PrintStream OUT = new PrintStream(System.out, true, StandardCharsets.UTF_8);

  public static void main(String[] args) throws Exception {
    switch (args[0]) {
      case "dates" -> dates();
      case "close" -> close();
      case "reader" -> reader();
      case "copy" -> copy();
      default -> throw new IllegalArgumentException(args[0]);
    }
  }

  // -------------------------------------------------------------------------
  // DateTools.stringToTime
  // -------------------------------------------------------------------------

  /** Texts cut or completed with digits to each length. */
  private static final String[] DATES = {
    "20040921135011123",
    "-1230921135011123",
    " 1230921135011123",
    "\t 230921135011123",
    "12a40921135011123",
    "1E309211350111234",
    "1E-10921135011123",
    "5E-10921135011123",
    "9E990921135011123",
    "1E 30921135011123",
    "1E100921135011123",
    "NaN10921135011123",
    "-NaN0921135011123",
    "\u221e1230921135011123",
    "-\u221e120921135011123",
    "1.230921135011123",
    ".1230921135011123",
    "12-30921135011123",
    "--120921135011123",
    "- 120921135011123",
    "+1230921135011123",
    "0000000000000000000",
    "99999999999999999",
    "15821004235959999",
    "15821005000000000",
    "15821014000000000",
    "15821015000000000",
    "00010101000000000",
    "2004-1-1-1-1-1-10",
    "2004 1 1 1 1 1 10",
    "2004  21135011123",
    "20041 3 1 1 1  10",
    "20049999999999999",
    "2004\u0661\u0662\u0661\u0665135011123",
    "\uff12\uff10\uff10\uff140921135011123",
    "20\u066a40921135011123",
    "200 0921135011123",
    "2004092113501112x",
    "200409211350111 1",
    "20040921135011 -1",
    "200409211350111E1",
    "200409211350111E9",
    "20040921135011x12",
    "    0921135011123",
    "abcdefghijklmnopq",
  };

  private static final int[] LENGTHS = {4, 6, 8, 10, 12, 14, 17};

  private static final String ALPHABET = "0123456789012345678901234567890123456789  \t-E.xN\u221e\u0663";

  private static void dates() {
    for (int length : LENGTHS) {
      for (String date : DATES) {
        date(date.substring(0, Math.min(length, date.length())));
      }
      Random random = new Random(length);
      for (int i = 0; i < 200; i++) {
        StringBuilder date = new StringBuilder();
        while (date.length() < length) {
          date.append(ALPHABET.charAt(random.nextInt(ALPHABET.length())));
        }
        date(date.toString());
      }
    }
    // lengths without a format
    for (String date :
        new String[] {"", "2", "200", "20040", "2004092", "200409211350111234", "2004092113501112"}) {
      date(date);
    }
  }

  private static void date(String date) {
    String result;
    try {
      result = Long.toString(DateTools.stringToTime(date));
    } catch (ParseException e) {
      result = "ParseException";
      if (!e.getMessage().equals("Input is not a valid date string: " + date)) {
        throw new AssertionError(e);
      }
    }
    StringBuilder escaped = new StringBuilder();
    for (char c : date.toCharArray()) {
      escaped.append(String.format(Locale.ROOT, "%04x", (int) c));
    }
    OUT.println(escaped + " " + result);
  }

  // -------------------------------------------------------------------------
  // Tokenizer.close()
  // -------------------------------------------------------------------------

  /** A reader whose first {@code failures} closes fail. */
  private static final class FailingReader extends Reader {
    private int failures;
    private final boolean unchecked;

    FailingReader(int failures, boolean unchecked) {
      this.failures = failures;
      this.unchecked = unchecked;
    }

    @Override
    public int read(char[] buf, int off, int len) {
      return -1;
    }

    @Override
    public void close() throws IOException {
      OUT.println("  reader close");
      if (failures-- > 0) {
        if (unchecked) {
          throw new IllegalStateException("close failed");
        }
        throw new IOException("close failed");
      }
    }
  }

  /** A tokenizer whose {@code close()} has code after {@code super.close()} and a {@code finally}. */
  private static final class ClosingTokenizer extends Tokenizer {
    @Override
    public boolean incrementToken() throws IOException {
      return input.read() != -1;
    }

    @Override
    public void close() throws IOException {
      try {
        super.close();
        OUT.println("  after super.close()");
      } finally {
        OUT.println("  finally");
      }
    }
  }

  private interface Step {
    void run() throws Exception;
  }

  private static void step(String name, Step step) {
    OUT.println(name);
    try {
      step.run();
      OUT.println("  ok");
    } catch (Exception e) {
      OUT.println("  " + e);
    }
  }

  private static void close() {
    for (boolean unchecked : new boolean[] {false, true}) {
      Tokenizer tokenizer = new ClosingTokenizer();
      step("close without a reader", tokenizer::close);
      step("setReader", () -> tokenizer.setReader(new FailingReader(2, unchecked)));
      step("reset", tokenizer::reset);
      step("incrementToken", tokenizer::incrementToken);
      for (int i = 0; i < 2; i++) {
        step("close", tokenizer::close);
        step("setReader", () -> tokenizer.setReader(new FailingReader(0, unchecked)));
        step("incrementToken", tokenizer::incrementToken);
      }
      step("close", tokenizer::close);
      step("close", tokenizer::close);
      step("incrementToken", tokenizer::incrementToken);
      step("setReader", () -> tokenizer.setReader(new FailingReader(0, unchecked)));
    }
  }

  // -------------------------------------------------------------------------
  // StringReader
  // -------------------------------------------------------------------------

  private static void reader() {
    StringReader reader = new StringReader("ab");
    char[] buf = new char[1];
    step("read", () -> OUT.println("  " + reader.read(buf, 0, 1)));
    step("close", reader::close);
    for (int i = 0; i < 2; i++) {
      step("read", () -> OUT.println("  " + reader.read(buf, 0, 1)));
      step("read nothing", () -> OUT.println("  " + reader.read(buf, 0, 0)));
      step("ready", () -> OUT.println("  " + reader.ready()));
      step("reset", reader::reset);
      step("markSupported", () -> OUT.println("  " + reader.markSupported()));
      step("close", reader::close);
    }
  }

  // -------------------------------------------------------------------------
  // AttributeImpl.copyTo
  // -------------------------------------------------------------------------

  private static AttributeImpl filled(AttributeImpl att) {
    switch (att) {
      case PackedTokenAttributeImpl a -> {
        a.append("abc");
        a.setOffset(1, 4);
        a.setPositionIncrement(2);
        a.setPositionLength(3);
        a.setType("T");
        a.setTermFrequency(5);
      }
      case CharTermAttributeImpl a -> a.append("xyz");
      case OffsetAttributeImpl a -> a.setOffset(6, 8);
      case PositionIncrementAttributeImpl a -> a.setPositionIncrement(9);
      case PositionLengthAttributeImpl a -> a.setPositionLength(10);
      case TypeAttributeImpl a -> a.setType("U");
      case TermFrequencyAttributeImpl a -> a.setTermFrequency(11);
      case KeywordAttributeImpl a -> a.setKeyword(true);
      case FlagsAttributeImpl a -> a.setFlags(12);
      case PayloadAttributeImpl a -> a.setPayload(new BytesRef(new byte[] {1, 2}));
      case BytesTermAttributeImpl a -> a.setBytesRef(new BytesRef(new byte[] {3}));
      case SentenceAttributeImpl a -> a.setSentenceIndex(13);
      case BoostAttributeImpl a -> a.setBoost(2.5f);
      case MaxNonCompetitiveBoostAttributeImpl a -> {
        a.setMaxNonCompetitiveBoost(1.5f);
        a.setCompetitiveTerm(new BytesRef("q"));
      }
      default -> throw new AssertionError(att);
    }
    return att;
  }

  private static void copy() {
    List<Supplier<AttributeImpl>> classes = new ArrayList<>();
    classes.add(PackedTokenAttributeImpl::new);
    classes.add(CharTermAttributeImpl::new);
    classes.add(OffsetAttributeImpl::new);
    classes.add(PositionIncrementAttributeImpl::new);
    classes.add(PositionLengthAttributeImpl::new);
    classes.add(TypeAttributeImpl::new);
    classes.add(TermFrequencyAttributeImpl::new);
    classes.add(KeywordAttributeImpl::new);
    classes.add(FlagsAttributeImpl::new);
    classes.add(PayloadAttributeImpl::new);
    classes.add(BytesTermAttributeImpl::new);
    classes.add(SentenceAttributeImpl::new);
    classes.add(BoostAttributeImpl::new);
    classes.add(MaxNonCompetitiveBoostAttributeImpl::new);
    for (int source = 0; source < classes.size(); source++) {
      for (int target = 0; target < classes.size(); target++) {
        AttributeImpl to = classes.get(target).get();
        String result = "copied";
        try {
          filled(classes.get(source).get()).copyTo(to);
        } catch (ClassCastException e) {
          // the class of the target is named by its Rust type in the port
          String message = e.getMessage();
          String cast = " cannot be cast to class ";
          int start = message.indexOf(cast) + cast.length();
          result = "ClassCastException " + message.substring(start, message.indexOf(' ', start));
        }
        OUT.println(source + " " + target + " " + result + " " + to.reflectAsString(true));
      }
    }
  }
}
