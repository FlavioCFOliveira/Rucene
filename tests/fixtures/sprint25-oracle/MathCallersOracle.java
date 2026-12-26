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

import java.lang.reflect.Method;
import java.util.HexFormat;
import org.apache.lucene.document.LatLonShape;
import org.apache.lucene.document.XYShape;
import org.apache.lucene.geo.Line;
import org.apache.lucene.geo.Rectangle;
import org.apache.lucene.geo.XYLine;
import org.apache.lucene.util.BytesRef;

/**
 * Prints the results of the Lucene methods that call {@code Math.acos}, {@code hypot} and {@code
 * log1p}. The arguments are pairs of a latitude and a radius for {@code Rectangle.axisLat}; the
 * other inputs are seeded.
 */
public class MathCallersOracle {
  static final int DRAWS = 2000;

  static long state = 890;

  /** SplitMix64, as a double of [0, 1). */
  static double unit() {
    state += 0x9E3779B97F4A7C15L;
    long z = state;
    z = (z ^ (z >>> 30)) * 0xBF58476D1CE4E5B9L;
    z = (z ^ (z >>> 27)) * 0x94D049BB133111EBL;
    return ((z ^ (z >>> 31)) >>> 11) * 0x1.0p-53;
  }

  static String hex(BytesRef b) {
    return HexFormat.of().formatHex(b.bytes, b.offset, b.offset + b.length);
  }

  public static void main(String[] args) throws Exception {
    for (int i = 0; i < args.length; i += 2) {
      double lat = Rectangle.axisLat(Double.parseDouble(args[i]), Double.parseDouble(args[i + 1]));
      System.out.println("axisLat " + Long.toHexString(Double.doubleToLongBits(lat)));
    }
    for (int i = 0; i < DRAWS; i++) {
      int points = 2 + i % 4;
      double[] lats = new double[points];
      double[] lons = new double[points];
      for (int p = 0; p < points; p++) {
        lats[p] = unit() * 180 - 90;
        lons[p] = unit() * 360 - 180;
      }
      Line line = new Line(lats, lons);
      System.out.println("line " + hex(LatLonShape.createDocValueField("f", line).binaryValue()));
      float[] x = new float[points];
      float[] y = new float[points];
      for (int p = 0; p < points; p++) {
        x[p] = (float) (unit() * 2e6 - 1e6);
        y[p] = (float) (unit() * 2e6 - 1e6);
      }
      XYLine xyLine = new XYLine(x, y);
      System.out.println("xyLine " + hex(XYShape.createDocValueField("f", xyLine).binaryValue()));
    }
    Method softplus =
        Class.forName("org.apache.lucene.search.LogOddsFusionScorer")
            .getDeclaredMethod("softplus", float.class);
    softplus.setAccessible(true);
    for (int i = 0; i < DRAWS; i++) {
      float value = (float) softplus.invoke(null, (float) (unit() * 50 - 28));
      System.out.println("softplus " + Integer.toHexString(Float.floatToIntBits(value)));
    }
  }
}
