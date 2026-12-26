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
import java.nio.charset.StandardCharsets;
import java.util.StringJoiner;
import org.apache.lucene.document.Document;
import org.apache.lucene.document.Field;
import org.apache.lucene.document.StringField;
import org.apache.lucene.geo.Component2D;
import org.apache.lucene.geo.LatLonGeometry;
import org.apache.lucene.geo.Line;
import org.apache.lucene.geo.Polygon;
import org.apache.lucene.geo.Rectangle;
import org.apache.lucene.geo.XYGeometry;
import org.apache.lucene.geo.XYLine;
import org.apache.lucene.geo.XYPolygon;
import org.apache.lucene.geo.XYRectangle;
import org.apache.lucene.index.DirectoryReader;
import org.apache.lucene.index.FreqAndNormBuffer;
import org.apache.lucene.index.Impacts;
import org.apache.lucene.index.ImpactsSource;
import org.apache.lucene.index.IndexWriter;
import org.apache.lucene.index.IndexWriterConfig;
import org.apache.lucene.index.LeafReaderContext;
import org.apache.lucene.index.NoMergePolicy;
import org.apache.lucene.index.SerialMergeScheduler;
import org.apache.lucene.index.TieredMergePolicy;
import org.apache.lucene.search.MaxScoreCache;
import org.apache.lucene.search.similarities.Similarity.SimScorer;
import org.apache.lucene.store.ByteBuffersDirectory;
import org.apache.lucene.store.Directory;

/**
 * What {@code Math.min} and {@code Math.max} give to the callers of Lucene 10.6.1 for a NaN and for
 * zeros of either sign.
 *
 * <p>Usage: {@code MinMaxOracle geometries | merges | impacts}.
 */
public class MinMaxOracle {

  private static final PrintStream OUT = new PrintStream(System.out, true, StandardCharsets.UTF_8);

  public static void main(String[] args) throws Exception {
    switch (args[0]) {
      case "geometries" -> geometries();
      case "merges" -> merges();
      case "impacts" -> impacts();
      default -> throw new IllegalArgumentException(args[0]);
    }
  }

  private static String bits(double... values) {
    StringJoiner line = new StringJoiner(" ");
    for (double value : values) {
      line.add(Double.toString(value));
    }
    return line.toString();
  }

  private static String box(Component2D box) {
    return bits(box.getMinX(), box.getMaxX(), box.getMinY(), box.getMaxY());
  }

  /** Bounding boxes with a side that zeros of both signs reach, in every order. */
  private static void geometries() {
    for (int signs = 0; signs < 16; signs++) {
      double[] zeros = new double[4];
      for (int i = 0; i < 4; i++) {
        zeros[i] = (signs >> i & 1) == 0 ? 0.0 : -0.0;
      }
      for (double side : new double[] {-5, 5}) {
        // The zeros are the maxima on the side -5 and the minima on the side 5.
        double[] a = {zeros[0], side, side, zeros[1], zeros[0]};
        double[] b = {zeros[2], zeros[3], side, side, zeros[2]};
        float[] fa = new float[a.length];
        float[] fb = new float[b.length];
        for (int i = 0; i < a.length; i++) {
          fa[i] = (float) a[i];
          fb[i] = (float) b[i];
        }
        String name = signs + " " + side;
        Line line = new Line(a, b);
        OUT.println(
            name + " line " + bits(line.minLat, line.maxLat, line.minLon, line.maxLon));
        Polygon polygon = new Polygon(a, b);
        OUT.println(
            name
                + " polygon "
                + bits(polygon.minLat, polygon.maxLat, polygon.minLon, polygon.maxLon));
        XYLine xyLine = new XYLine(fa, fb);
        OUT.println(
            name + " xy line " + bits(xyLine.minX, xyLine.maxX, xyLine.minY, xyLine.maxY));
        XYPolygon xyPolygon = new XYPolygon(fa, fb);
        OUT.println(
            name
                + " xy polygon "
                + bits(xyPolygon.minX, xyPolygon.maxX, xyPolygon.minY, xyPolygon.maxY));

        double low = Math.min(side, 0);
        double high = Math.max(side, 0);
        Rectangle[] boxes = new Rectangle[2];
        XYRectangle[] xyBoxes = new XYRectangle[2];
        Polygon[] polygons = new Polygon[2];
        for (int i = 0; i < 2; i++) {
          double x = zeros[2 * i];
          double y = zeros[2 * i + 1];
          boxes[i] =
              side < 0 ? new Rectangle(low, y, low - i, x) : new Rectangle(y, high, x, high + i);
          xyBoxes[i] =
              side < 0
                  ? new XYRectangle((float) low - i, (float) x, (float) low, (float) y)
                  : new XYRectangle((float) x, (float) high + i, (float) y, (float) high);
          polygons[i] =
              new Polygon(new double[] {y, side, side, y}, new double[] {x, x, side, x});
        }
        Rectangle union = Rectangle.fromPolygon(polygons);
        OUT.println(
            name + " union " + bits(union.minLat, union.maxLat, union.minLon, union.maxLon));
        OUT.println(name + " tree " + box(LatLonGeometry.create(boxes)));
        OUT.println(name + " xy tree " + box(XYGeometry.create(xyBoxes)));
      }
    }
    for (double radius : new double[] {Double.NaN, 1000, 2e7, Double.POSITIVE_INFINITY}) {
      String result;
      try {
        Rectangle box = Rectangle.fromPointDistance(10, 20, radius);
        result = bits(box.minLat, box.maxLat, box.minLon, box.maxLon);
      } catch (IllegalArgumentException e) {
        result = e.toString();
      }
      OUT.println("radius " + radius + " " + result);
    }
  }

  /**
   * {@code setSegmentsPerTier} takes a NaN. The floor size equals the largest merged size, because
   * the loop that counts the allowed segments does not end otherwise.
   */
  private static void merges() throws IOException {
    for (double segmentsPerTier : new double[] {Double.NaN, 2, 10}) {
      for (int concurrency : new int[] {1, 50}) {
        try (Directory dir = new ByteBuffersDirectory()) {
          IndexWriterConfig config = new IndexWriterConfig(null);
          config.setMergePolicy(NoMergePolicy.INSTANCE);
          try (IndexWriter writer = new IndexWriter(dir, config)) {
            for (int i = 0; i < 20; i++) {
              for (int j = 0; j <= i % 3; j++) {
                Document doc = new Document();
                doc.add(new StringField("f", "v" + i, Field.Store.NO));
                writer.addDocument(doc);
              }
              writer.commit();
            }
          }
          TieredMergePolicy policy = new TieredMergePolicy();
          policy.setSegmentsPerTier(segmentsPerTier);
          policy.setTargetSearchConcurrency(concurrency);
          policy.setFloorSegmentMB(100);
          policy.setMaxMergedSegmentMB(100);
          config = new IndexWriterConfig(null);
          config.setMergePolicy(policy);
          config.setMergeScheduler(new SerialMergeScheduler());
          try (IndexWriter writer = new IndexWriter(dir, config)) {
            writer.maybeMerge();
            writer.commit();
          }
          try (DirectoryReader reader = DirectoryReader.open(dir)) {
            StringJoiner sizes = new StringJoiner(" ");
            for (LeafReaderContext leaf : reader.leaves()) {
              sizes.add(Integer.toString(leaf.reader().maxDoc()));
            }
            OUT.println("tier " + segmentsPerTier + " " + concurrency + " segments " + sizes);
          }
        }
      }
    }
  }

  /** The largest score of a block, when the similarity gives NaN for one of its impacts. */
  private static void impacts() throws IOException {
    float[] scores = {1, 5, Float.NaN, 3, 0f, -0f};
    for (int count = 1; count <= scores.length; count++) {
      for (int first = 0; first + count <= scores.length; first++) {
        FreqAndNormBuffer block = new FreqAndNormBuffer();
        for (int i = first; i < first + count; i++) {
          block.add(i + 1, i + 1);
        }
        ImpactsSource source =
            new ImpactsSource() {
              @Override
              public void advanceShallow(int target) {}

              @Override
              public Impacts getImpacts() {
                return new Impacts() {
                  @Override
                  public int numLevels() {
                    return 1;
                  }

                  @Override
                  public int getDocIdUpTo(int level) {
                    return 100;
                  }

                  @Override
                  public FreqAndNormBuffer getImpacts(int level) {
                    return block;
                  }
                };
              }
            };
        MaxScoreCache cache =
            new MaxScoreCache(
                source,
                new SimScorer() {
                  @Override
                  public float score(float freq, long norm) {
                    // The constructor asks for the score of the largest frequency.
                    return freq > scores.length ? 9 : scores[(int) freq - 1];
                  }
                });
        cache.advanceShallow(0);
        OUT.println("impacts " + first + " " + count + " " + bits(cache.getMaxScore(100)));
      }
    }
  }
}
