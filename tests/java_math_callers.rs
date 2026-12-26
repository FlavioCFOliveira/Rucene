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

//! The Lucene methods that call `Math.acos`, `hypot` and `log1p` return the
//! results of Lucene 10.6.1 on a JVM with its default settings (rmp #890): the C
//! library of the platform, which `f64::acos` and the like call, rounds some of
//! them differently.
//!
//! `MathCallersOracle.java` in `tests/fixtures/sprint25-oracle` prints the same
//! lines. The angles of the tessellator are private; the tests of
//! `src/geo/tessellator.rs` cover them.

mod jvm_fixture;

use std::fmt::Write;
use std::path::Path;
use std::process::Command;

use rucene::document::{LatLonShape, XYShape};
use rucene::geo::{Line, Rectangle, XYLine};
use rucene::search::softplus;
use rucene::util::BytesRef;

const DRAWS: usize = 2000;

/// A latitude in degrees and a radius in metres. `f64::acos` changes the last
/// digit of `axis_lat` for each.
const CIRCLES: [(f64, f64); 16] = [
    (32.25, 971000.0),
    (-20.75, 592000.0),
    (-27.75, 442000.0),
    (7.25, 140000.0),
    (-7.75, 793000.0),
    (49.25, 724000.0),
    (48.25, 495000.0),
    (-2.75, 314000.0),
    (-18.75, 308000.0),
    (-42.75, 425000.0),
    (-22.75, 511000.0),
    (-20.75, 400000.0),
    (-22.75, 760000.0),
    (29.25, 330000.0),
    (-37.75, 447000.0),
    (-16.75, 636000.0),
];

/// The draws of the Java program: SplitMix64, as a double of [0, 1).
struct Gen(u64);

impl Gen {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 * f64::from_bits(0x3CA0_0000_0000_0000) // 0x1.0p-53
    }
}

fn hex(bytes: &BytesRef) -> String {
    bytes.slice().iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").unwrap();
        text
    })
}

fn rucene_lines() -> Vec<String> {
    let mut lines = Vec::new();
    for (lat, radius) in CIRCLES {
        let lat = Rectangle::axis_lat(lat, radius);
        lines.push(format!("axisLat {:x}", lat.to_bits()));
    }
    let mut gen = Gen(890);
    for i in 0..DRAWS {
        let points = 2 + i % 4;
        let (lats, lons): (Vec<f64>, Vec<f64>) = (0..points)
            .map(|_| (gen.unit() * 180.0 - 90.0, gen.unit() * 360.0 - 180.0))
            .unzip();
        let line = Line::new(lats, lons).unwrap();
        let field = LatLonShape::create_doc_value_field_line("f", &line).unwrap();
        lines.push(format!("line {}", hex(field.binary_value())));
        let (x, y): (Vec<f32>, Vec<f32>) = (0..points)
            .map(|_| {
                (
                    (gen.unit() * 2e6 - 1e6) as f32,
                    (gen.unit() * 2e6 - 1e6) as f32,
                )
            })
            .unzip();
        let line = XYLine::new(x, y).unwrap();
        let field = XYShape::create_doc_value_field_line("f", &line).unwrap();
        lines.push(format!("xyLine {}", hex(field.binary_value())));
    }
    for _ in 0..DRAWS {
        let value = softplus((gen.unit() * 50.0 - 28.0) as f32);
        lines.push(format!("softplus {:x}", value.to_bits()));
    }
    lines
}

#[test]
fn acos_hypot_and_log1p_return_the_results_of_lucene_10_6_1() {
    let output = jvm_fixture::launch(
        Command::new("java")
            .arg("-cp")
            .arg(jvm_fixture::jar(jvm_fixture::LUCENE_10_6_1, "lucene-core"))
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/sprint25-oracle/MathCallersOracle.java"),
            )
            .args(
                CIRCLES
                    .iter()
                    .flat_map(|(lat, radius)| [lat, radius])
                    .map(f64::to_string),
            ),
    )
    .output()
    .expect("a JDK 25 is required to run the oracle");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let java = String::from_utf8(output.stdout).expect("UTF-8");
    let java: Vec<&str> = java.lines().collect();
    let rucene = rucene_lines();
    assert_eq!(java.len(), rucene.len());

    let mut report = String::new();
    for method in ["axisLat", "line", "xyLine", "softplus"] {
        let mut different = java
            .iter()
            .zip(&rucene)
            .filter(|(j, r)| j.split(' ').next() == Some(method) && j != r);
        if let Some((j, r)) = different.next() {
            let count = 1 + different.count();
            writeln!(report, "{method}: {count} differ; Lucene {j}, Rucene {r}").unwrap();
        }
    }
    assert!(report.is_empty(), "{report}");
}
