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

//! `Math.min` and `Math.max` in `lucene/spatial-extras`, spatial4j and the S2
//! geometry library give NaN when one operand is NaN, and put `-0.0` below
//! `0.0`: `SpatialExtrasOracle.java minMax` and Rucene print the same lines.

#[path = "../../../tests/sprint17_oracle/mod.rs"]
mod sprint17_oracle;

use std::any::Any;
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use rucene::document::Document;
use rucene::error::Result;
use rucene::index::index_writer::IndexWriter;
use rucene::index::index_writer_config::IndexWriterConfig;
use rucene::index::{directory_reader, LeafReader, LeafReaderContext};
use rucene::search::double_values_source::DoubleValuesSource;
use rucene::search::{Explanation, SegmentCacheable};
use rucene::store::{ByteBuffersDirectory, Directory};
use rucene::util::java_fmt::double_to_string as text;
use rucene::util::BytesRef;
use rucene_spatial_extras::bbox::b_box_overlap_ratio_value_source::BBoxOverlapRatioValueSource;
use rucene_spatial_extras::shape_values::ShapeValues;
use rucene_spatial_extras::shape_values_source::ShapeValuesSource;
use rucene_spatial_extras::util::shape_field_cache::ShapeFieldCache;
use rucene_spatial_extras::util::shape_field_cache_distance_value_source::ShapeFieldCacheDistanceValueSource;
use rucene_spatial_extras::util::shape_field_cache_provider::{
    ShapeFieldCacheProvider, ShapeFieldCacheProviderBase,
};
use rucene_test_framework::util::java_exceptions::java_class_name;
use s2_geometry::r1_interval::R1Interval;
use s2_geometry::s1_interval::S1Interval;
use s2_geometry::s2::S2;
use s2_geometry::s2_cap::S2Cap;
use s2_geometry::s2_edge_util::{RectBounder, S2EdgeUtil, XYZPruner};
use s2_geometry::s2_lat_lng::S2LatLng;
use s2_geometry::s2_lat_lng_rect::S2LatLngRect;
use s2_geometry::s2_point::S2Point;
use spatial4j::context::spatial_context::{SpatialContext, SpatialContextRef};
use spatial4j::context::spatial_context_factory::{
    SpatialContextFactory, SpatialContextFactoryOps,
};
use spatial4j::distance::distance_utils::DistanceUtils;
use spatial4j::shape::point::Point;
use spatial4j::shape::r#impl::b_box_calculator::BBoxCalculator;
use spatial4j::shape::r#impl::buffered_line::BufferedLine;
use spatial4j::shape::r#impl::geo_circle::GeoCircle;
use spatial4j::shape::r#impl::point_impl::PointImpl;
use spatial4j::shape::r#impl::rectangle_impl::RectangleImpl;
use spatial4j::shape::rectangle::Rectangle;
use spatial4j::shape::shape::Shape;
use sprint17_oracle::Module;

const NAN: f64 = f64::NAN;

/// `SpatialExtrasOracle.line`: the result, or the class of the exception.
fn line(out: &mut String, name: &str, result: impl FnOnce() -> Result<String>) {
    let text = match catch_unwind(AssertUnwindSafe(result)) {
        Ok(Ok(text)) => text,
        Ok(Err(error)) => java_class_name(&error),
        // `debug_assert!` stands for Java's `assert`.
        Err(_) => "java.lang.AssertionError".to_string(),
    };
    out.push_str(&format!("{name}: {text}\n"));
}

fn lohi(interval: &R1Interval) -> String {
    format!("{} {}", text(interval.lo()), text(interval.hi()))
}

fn four(values: [f64; 4]) -> String {
    values.map(text).join(" ")
}

fn bounds(r: &dyn Rectangle) -> String {
    four([r.get_min_x(), r.get_max_x(), r.get_min_y(), r.get_max_y()])
}

fn s2(values: &[f64], out: &mut String) {
    let points = [
        S2Point::new(1.0, 0.0, 0.0),
        S2Point::new(0.0, 1.0, 0.0),
        S2Point::new(-0.0, 0.6, 0.8),
        S2Point::new(NAN, 1.0, 0.0),
        S2Point::new(0.0, NAN, NAN),
    ];
    for &a in values {
        let cap = S2Cap::from_axis_height(points[0], a);
        let a_text = text(a);
        line(out, &format!("cap area {a_text}"), || Ok(text(cap.area())));
        line(out, &format!("cap complement {a_text}"), || {
            Ok(text(cap.complement().height()))
        });
        for &b in values {
            let ab = format!("{a_text} {}", text(b));
            line(out, &format!("cap cap {ab}"), || {
                let other = S2Cap::from_axis_height(points[1], b);
                Ok(text(cap.add_cap(&other).height()))
            });
            let lat_lng = S2LatLng::from_radians(a, b);
            line(out, &format!("normalized {ab}"), || {
                Ok(text(lat_lng.normalized().lat().radians()))
            });
            for &c in values {
                let c_text = text(c);
                line(out, &format!("distance {ab} {c_text}"), || {
                    let other = S2LatLng::from_radians(c, a);
                    Ok(text(lat_lng.get_distance(&other).radians()))
                });
                line(out, &format!("rect distance {ab} {c_text}"), || {
                    let rect = S2LatLngRect::new(R1Interval::new(a, b), S1Interval::new(-1.0, 1.0));
                    let point = S2LatLng::from_radians(c, 0.0);
                    Ok(text(rect.get_distance_to_point(&point)?.radians()))
                });
                for &d in values {
                    let first = R1Interval::new(a, b);
                    let second = R1Interval::new(c, d);
                    let name = format!("{ab} {c_text} {}", text(d));
                    line(out, &format!("union {name}"), || {
                        Ok(lohi(&first.union(&second)))
                    });
                    line(out, &format!("intersection {name}"), || {
                        Ok(lohi(&first.intersection(&second)))
                    });
                }
            }
        }
        for (i, point) in points.iter().enumerate() {
            line(out, &format!("cap point {a_text} {i}"), || {
                Ok(text(cap.add_point(point).height()))
            });
        }
    }
    let crosses = [1.0, f64::INFINITY, NAN];
    let near = S2Point::normalize(&S2Point::new(1.0, 1.0, 0.5));
    for (i, z) in crosses.into_iter().enumerate() {
        let cross = S2Point::new(0.0, 0.0, z);
        line(out, &format!("edge distance {i}"), || {
            let distance =
                S2EdgeUtil::get_distance_with_cross(&near, &points[0], &points[1], &cross)?;
            Ok(text(distance.radians()))
        });
        line(out, &format!("wide edge distance {i}"), || {
            let (a, b) = (S2Point::new(0.6, -0.8, 0.0), S2Point::new(-0.6, 0.8, 0.0));
            let distance = S2EdgeUtil::get_distance_with_cross(&near, &a, &b, &cross)?;
            Ok(text(distance.radians()))
        });
    }
    for (i, a) in points.iter().enumerate() {
        for (j, b) in points.iter().enumerate() {
            for (k, c) in points.iter().enumerate() {
                line(out, &format!("girard {i} {j} {k}"), || {
                    Ok(text(S2::girard_area(a, b, c)))
                });
                line(out, &format!("signed area {i} {j} {k}"), || {
                    Ok(text(S2::signed_area(a, b, c)))
                });
                line(out, &format!("pruner {i} {j} {k}"), || {
                    let mut pruner = XYZPruner::new();
                    pruner.add_edge_to_bounds(a, b);
                    pruner.add_edge_to_bounds(&points[0], &points[1]);
                    // Only the x of these two points is outside the bounds.
                    pruner.set_first_intersect_point(S2Point::new(5.0, 0.0, 0.0));
                    let first = pruner.intersects(S2Point::new(5.0, 0.0, 0.0));
                    let second = pruner.intersects(*c);
                    Ok(format!("{first} {second}"))
                });
            }
            line(out, &format!("bounder {i} {j}"), || {
                let mut bounder = RectBounder::new();
                bounder.add_point(*a);
                bounder.add_point(*b);
                bounder.add_point(S2Point::new(0.6, -0.6, 0.5));
                Ok(lohi(&bounder.get_bound().lat()))
            });
        }
    }
}

fn point(x: f64, y: f64, ctx: &Arc<SpatialContext>) -> Arc<dyn Point> {
    PointImpl::new(x, y, Some(SpatialContextRef::from(ctx)))
}

fn rectangle(sides: [f64; 4], ctx: &Arc<SpatialContext>) -> Arc<dyn Rectangle> {
    let [min_x, max_x, min_y, max_y] = sides;
    RectangleImpl::new(
        min_x,
        max_x,
        min_y,
        max_y,
        Some(SpatialContextRef::from(ctx)),
    )
}

fn spatial4j(values: &[f64], geo: &Arc<SpatialContext>, out: &mut String) -> Result<()> {
    let mut factory = SpatialContextFactory::new();
    factory.geo = false;
    factory.world_bounds = Some(RectangleImpl::new(0.0, 10.0, -10.0, 0.0, None));
    let flat = factory.new_spatial_context()?;
    for &a in values {
        for &b in values {
            let ab = format!("{} {}", text(a), text(b));
            line(out, &format!("infinite norm {ab}"), || {
                Ok(text(DistanceUtils::vector_distance_with(
                    &[a, -1.0],
                    &[b, -2.0],
                    f64::INFINITY,
                    0.0,
                )))
            });
            line(out, &format!("boundary {ab}"), || {
                let mut boxes = BBoxCalculator::new(Arc::clone(&flat));
                boxes.expand_range_xy(a, b, b, a);
                boxes.expand_range_xy(b, a, a, b);
                Ok(four([
                    boxes.get_min_x(),
                    boxes.get_max_x(),
                    boxes.get_min_y(),
                    boxes.get_max_y(),
                ]))
            });
            line(out, &format!("skew {ab}"), || {
                let (p_a, p_b) = (point(0.0, a, geo), point(0.0, b, geo));
                Ok(text(BufferedLine::expand_buf_for_longitude_skew(
                    &*p_a, &*p_b, 1.0,
                )))
            });
            line(out, &format!("circle {ab}"), || {
                let circle = GeoCircle::new(point(a, b, geo), 100.0, geo);
                let to_point = circle.relate(point(-170.0, 5.0, geo).as_shape());
                let far = rectangle([170.0, 175.0, -10.0, 10.0], geo);
                let near = rectangle([-20.0, 20.0, -10.0, 10.0], geo);
                let to_far = circle.relate(far.as_shape());
                let to_near = circle.relate(near.as_shape());
                Ok(format!("{circle} {to_point} {to_far} {to_near}"))
            });
            for y in [-5.0, NAN] {
                line(out, &format!("buffered line {ab} {}", text(y)), || {
                    let buffered =
                        BufferedLine::new(point(a, y, &flat), point(a, y, &flat), 1.0, &flat)?;
                    Ok(bounds(&*buffered.get_bounding_box()))
                });
            }
            for ctx in [geo, &flat] {
                for distance in [0.0, 1.0, 95.0] {
                    let name = format!("buffered {} {ab} {}", ctx.is_geo(), text(distance));
                    line(out, &name, || {
                        let buffered = rectangle([a, b, a, b], ctx).get_buffered(distance, ctx)?;
                        Ok(bounds(&*buffered.get_bounding_box()))
                    });
                }
            }
        }
    }
    Ok(())
}

/// `SpatialExtrasOracle.oneShape`.
#[derive(Debug, Clone)]
struct OneShape(Arc<dyn Rectangle>);

impl ShapeValues for OneShape {
    fn advance_exact(&mut self, _doc: i32) -> Result<bool> {
        Ok(true)
    }

    fn value(&mut self) -> Result<Arc<dyn Shape>> {
        Ok(Arc::clone(&self.0) as Arc<dyn Shape>)
    }
}

impl SegmentCacheable for OneShape {
    fn is_cacheable(&self, _ctx: &LeafReaderContext) -> bool {
        true
    }
}

impl fmt::Display for OneShape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OneShape")
    }
}

impl ShapeValuesSource for OneShape {
    fn get_values(&self, _ctx: &LeafReaderContext) -> Result<Box<dyn ShapeValues>> {
        Ok(Box::new(self.clone()))
    }

    fn source_eq(&self, _other: &dyn ShapeValuesSource) -> bool {
        false
    }

    fn source_hash(&self) -> i32 {
        0
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A provider whose document 0 has the points at the longitudes `lons`.
struct Points {
    base: ShapeFieldCacheProviderBase<dyn Point>,
    ctx: Arc<SpatialContext>,
    lons: [f64; 2],
}

impl ShapeFieldCacheProvider<dyn Point> for Points {
    fn provider_base(&self) -> &ShapeFieldCacheProviderBase<dyn Point> {
        &self.base
    }

    fn read_shape(&self, _term: &BytesRef) -> Option<Arc<dyn Point>> {
        None
    }

    fn provider_to_string(&self) -> String {
        "Points".to_string()
    }

    fn get_cache(&self, _reader: &Arc<dyn LeafReader>) -> Result<Arc<ShapeFieldCache<dyn Point>>> {
        let mut cache = ShapeFieldCache::new(1, 2);
        for x in self.lons {
            cache.add(0, point(x, 0.0, &self.ctx));
        }
        Ok(Arc::new(cache))
    }
}

fn spatial_extras(geo: &Arc<SpatialContext>, out: &mut String) -> Result<()> {
    let boxes = [
        [NAN, NAN, NAN, NAN],
        [-10.0, 0.0, -10.0, 0.0],
        [-0.0, 10.0, -0.0, 10.0],
        [-10.0, -0.0, -10.0, -0.0],
        [0.0, 10.0, 0.0, 10.0],
        [170.0, -170.0, -5.0, 5.0],
        [160.0, -0.0, -5.0, 5.0],
    ]
    .map(|sides| rectangle(sides, geo));
    let dir: Arc<dyn Directory> = Arc::new(ByteBuffersDirectory::new());
    let writer = IndexWriter::new(Arc::clone(&dir), IndexWriterConfig::new())?;
    writer.add_document(&Document::new())?;
    writer.close()?;
    let reader = directory_reader::open(dir)?;
    let leaves = Arc::clone(&reader).leaves()?;
    let leaf = &leaves[0];
    for (i, query) in boxes.iter().enumerate() {
        for (j, target) in boxes.iter().enumerate() {
            for side in [0.0, 1.0, NAN] {
                line(out, &format!("overlap {i} {j} {}", text(side)), || {
                    let source = Arc::new(BBoxOverlapRatioValueSource::new(
                        Some(Arc::new(OneShape(Arc::clone(target)))),
                        true,
                        Arc::clone(query),
                        0.25,
                        side,
                    )?);
                    let score = Explanation::matched(1.0f32, "score", Vec::new());
                    let explanation = source.explain(leaf, 0, &score)?;
                    Ok(explanation.to_string().replace('\n', " "))
                });
            }
        }
    }
    for lons in [[1.0, NAN], [NAN, 1.0], [2.0, 1.0]] {
        let provider = Points {
            base: ShapeFieldCacheProviderBase::new("p", 2),
            ctx: Arc::clone(geo),
            lons,
        };
        let source = Arc::new(ShapeFieldCacheDistanceValueSource::new(
            Arc::clone(geo),
            Arc::new(provider),
            point(0.0, 0.0, geo),
            1.0,
        ));
        let mut distances = source.get_values(leaf, None)?;
        distances.advance_exact(0)?;
        out.push_str(&format!(
            "cached distance [{}]: {}\n",
            lons.map(text).join(", "),
            text(distances.double_value()?)
        ));
    }
    Ok(())
}

#[test]
fn min_and_max_keep_nan_and_the_order_of_zeros() {
    let java = sprint17_oracle::run(Module::SpatialExtras, "minMax", 0, &[]);
    let geo = SpatialContext::geo();
    let values = [NAN, 0.0, -0.0, 1.0, -1.0, 0.25];
    let mut rust = String::new();
    s2(&values, &mut rust);
    spatial4j(&values, &geo, &mut rust).unwrap();
    spatial_extras(&geo, &mut rust).unwrap();
    assert_eq!(java.lines().count(), rust.lines().count());
    let differences: Vec<String> = java
        .lines()
        .zip(rust.lines())
        // The oracle runs with `-ea`; a build without debug assertions goes on.
        .filter(|(java, _)| cfg!(debug_assertions) || !java.ends_with(": java.lang.AssertionError"))
        .filter(|(java, rust)| java != rust)
        .map(|(java, rust)| format!("java {java}\nrust {rust}"))
        .collect();
    assert!(
        differences.is_empty(),
        "{} lines differ:\n{}",
        differences.len(),
        differences.join("\n")
    );
}
