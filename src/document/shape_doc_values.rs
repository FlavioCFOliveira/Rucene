//! The binary doc-values representation of a shape, ported from
//! `org.apache.lucene.document`.
//!
//! [`LatLonShape`](crate::document::LatLonShape) and
//! [`XYShape`](crate::document::XYShape) index a shape as a flat list of
//! triangles. The same tessellation can instead be stored as a *single* binary
//! doc value, which this module writes and reads: the triangles are arranged
//! into a balanced binary tree (the same construction
//! `org.apache.lucene.geo.ComponentTree` performs in memory) and serialised
//! depth-first, every coordinate delta-encoded against its parent's maximum so
//! that a variable-length integer suffices. A spatial relation is then answered
//! by walking that tree straight out of the stored bytes, skipping whole
//! subtrees whose bounding box cannot match.

use std::sync::Arc;

use crate::document::shape_field::{DecodedTriangle, QueryRelation, TriangleType};
use crate::document::FieldType;
use crate::error::{to_int_exact, LuceneError, Result};
use crate::geo::encoding::{GeoEncodingUtils, XYEncodingUtils};
use crate::geo::geometry::{Point, Rectangle, XYPoint, XYRectangle};
use crate::geo::{Component2D, Geometry};
use crate::index::point_values::Relation;
use crate::index::{DocValuesType, IndexableField, IndexableFieldType};
use crate::search::Query;
use crate::store::{DataInput, DataOutput};
use crate::util::java_math;
use crate::util::selector::{intro_select, PivotOps};
use crate::util::BytesRef;

/// Doc-value format version, used to support backward compatibility for any
/// encoding change.
///
/// Equivalent to `ShapeDocValues.VERSION`.
pub const VERSION: u8 = 0;

// -----------------------------------------------------------------------------
// Encoder
// -----------------------------------------------------------------------------

/// Which coordinate system a shape doc value was encoded in.
///
/// Equivalent to `ShapeDocValues.Encoder` together with its two anonymous
/// implementations, in `LatLonShapeDocValues.getEncoder()` and
/// `XYShapeDocValues.getEncoder()`.
///
/// **Divergence from Lucene 10.6.1.** Java expresses the choice as an abstract
/// method returning a freshly allocated `Encoder` object. There are exactly two
/// implementations and they are stateless, so this port names them as an enum:
/// the dispatch is the same, the allocation disappears, and
/// [`ShapeDocValues`] stays `Clone` and `Debug`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShapeCoordinateSystem {
    /// Latitude/longitude degrees, encoded by
    /// [`GeoEncodingUtils`].
    Geographic,
    /// Unitless cartesian values, encoded by [`XYEncodingUtils`].
    Cartesian,
}

impl ShapeCoordinateSystem {
    /// Encodes an x coordinate.
    ///
    /// Equivalent to `ShapeDocValues.Encoder.encodeX(double)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) for a coordinate outside the
    /// system's valid range, exactly as the Java encoders do.
    pub fn encode_x(self, x: f64) -> Result<i32> {
        match self {
            Self::Geographic => GeoEncodingUtils::encode_longitude(x),
            Self::Cartesian => XYEncodingUtils::encode(x as f32),
        }
    }

    /// Encodes a y coordinate.
    ///
    /// Equivalent to `ShapeDocValues.Encoder.encodeY(double)`.
    ///
    /// # Errors
    ///
    /// As [`Self::encode_x`].
    pub fn encode_y(self, y: f64) -> Result<i32> {
        match self {
            Self::Geographic => GeoEncodingUtils::encode_latitude(y),
            Self::Cartesian => XYEncodingUtils::encode(y as f32),
        }
    }

    /// Decodes an x coordinate.
    ///
    /// Equivalent to `ShapeDocValues.Encoder.decodeX(int)`.
    pub fn decode_x(self, encoded: i32) -> f64 {
        match self {
            Self::Geographic => GeoEncodingUtils::decode_longitude(encoded),
            Self::Cartesian => XYEncodingUtils::decode(encoded) as f64,
        }
    }

    /// Decodes a y coordinate.
    ///
    /// Equivalent to `ShapeDocValues.Encoder.decodeY(int)`.
    pub fn decode_y(self, encoded: i32) -> f64 {
        match self {
            Self::Geographic => GeoEncodingUtils::decode_latitude(encoded),
            Self::Cartesian => XYEncodingUtils::decode(encoded) as f64,
        }
    }
}

// -----------------------------------------------------------------------------
// Variable-length sizes
// -----------------------------------------------------------------------------

/// Returns how many bytes a variable-length long occupies.
///
/// Equivalent to the static `ShapeDocValues.vLongSize(long)`.
pub fn v_long_size(i: i64) -> i32 {
    let mut i = i as u64;
    let mut size = 0;
    while i & !0x7F != 0 {
        i >>= 7;
        size += 1;
    }
    size + 1
}

/// Returns how many bytes a variable-length integer occupies.
///
/// Equivalent to the static `ShapeDocValues.vIntSize(int)`.
pub fn v_int_size(i: i32) -> i32 {
    let mut i = i as u32;
    let mut size = 0;
    while i & !0x7F != 0 {
        i >>= 7;
        size += 1;
    }
    size + 1
}

// -----------------------------------------------------------------------------
// Reader
// -----------------------------------------------------------------------------

/// Reads a shape doc value out of its serialised bytes.
///
/// Equivalent to the private inner class `ShapeDocValues.Reader`, which wraps a
/// `ByteArrayDataInput`. This port borrows the bytes instead of copying them,
/// so a relation walk allocates nothing.
struct SliceDataInput<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SliceDataInput<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    /// Equivalent to `Reader.clone()`: `new Reader(ShapeDocValues.this.data)`,
    /// a reader over the same bytes positioned at their start (not a copy of
    /// this reader's position).
    #[allow(dead_code)] // `Reader` overrides `DataInput.clone()`; Lucene 10.6.1 never calls it.
    fn clone_reader(&self) -> SliceDataInput<'a> {
        SliceDataInput::new(self.bytes)
    }

    /// Equivalent to `Reader.rewind()`.
    fn rewind(&mut self) {
        self.pos = 0;
    }

    /// Equivalent to `ByteArrayDataInput.getPosition()`.
    fn position(&self) -> usize {
        self.pos
    }

    /// What reading the byte at `pos` past the end raises: Java's reader is a
    /// `ByteArrayDataInput`, whose `readByte()` is `bytes[pos++]`
    /// (`ByteArrayDataInput.java:134-137`), so the JVM's
    /// `ArrayIndexOutOfBoundsException` — `Index <pos> out of bounds for
    /// length <length>`. It is not an `IOException`, so no `catch
    /// (IOException e)` wraps it.
    fn eof(&self) -> LuceneError {
        crate::store::array_index_out_of_bounds(self.pos as i32 as i64, self.bytes.len())
    }

    /// Reads the four variable longs of a bounding box, translating each back
    /// from the positive space it was written in.
    ///
    /// Equivalent to `Reader.readBBox()`.
    fn read_bbox(&mut self) -> Result<EncodedBounds> {
        let min_x = self.read_translated()?;
        let max_x = self.read_translated()?;
        let min_y = self.read_translated()?;
        let max_y = self.read_translated()?;
        Ok(EncodedBounds {
            min_x,
            max_x,
            min_y,
            max_y,
        })
    }

    /// Reads one variable long and translates it back by `Integer.MIN_VALUE`.
    fn read_translated(&mut self) -> Result<i32> {
        let raw = self.read_v_long()?;
        to_int_exact(raw + i64::from(i32::MIN))
    }

    /// Reads one variable long and subtracts it from `base`.
    ///
    /// This is the `Math.toIntExact(base - readVLong())` idiom the traversal
    /// applies to every delta-encoded coordinate.
    fn read_delta_from(&mut self, base: i32) -> Result<i32> {
        let raw = self.read_v_long()?;
        to_int_exact(i64::from(base) - raw)
    }
}

impl DataInput for SliceDataInput<'_> {
    /// `Object.toString()` of `org.apache.lucene.document.ShapeDocValues$Reader`, which declares no `toString()`.
    fn to_java_string(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(crate::index::index_reader::java_object_to_string(
            "org.apache.lucene.document.ShapeDocValues$Reader",
            self,
        ))
    }

    fn read_byte(&mut self) -> Result<u8> {
        let b = *self.bytes.get(self.pos).ok_or_else(|| self.eof())?;
        self.pos += 1;
        Ok(b)
    }

    fn read_bytes(&mut self, b: Option<&mut [u8]>, offset: usize, len: usize) -> Result<()> {
        let b = crate::store::require_array(b)?;
        // `System.arraycopy(bytes, pos, b, offset, len)`
        // (`ByteArrayDataInput.java:140-144`), with its checks and messages.
        crate::util::java_byte_arraycopy(
            self.bytes,
            self.pos as i32,
            b,
            offset as i32,
            len as i32,
        )?;
        self.pos += len;
        Ok(())
    }

    /// `ByteArrayDataInput.skipBytes(long)` (`ByteArrayDataInput.java:79-82`):
    /// `pos += count`, narrowed to an `int`, with no check of its own; a
    /// position past the end fails on the next read. A position Java would
    /// hold as a negative `int` is kept as its two's-complement `usize`.
    fn skip_bytes(&mut self, num_bytes: i64) -> Result<()> {
        self.pos = ((self.pos as i32 as i64).wrapping_add(num_bytes) as i32) as isize as usize;
        Ok(())
    }
}

/// The four header bits a serialised node carries.
///
/// Equivalent to the static helpers of `ShapeDocValues.Reader.Header`.
struct Header;

impl Header {
    /// Equivalent to `Header.readType(int)`.
    fn read_type(bits: i32) -> TriangleType {
        if bits & 0x04 == 0x04 {
            TriangleType::Point
        } else if bits & 0x08 == 0x08 {
            TriangleType::Line
        } else {
            TriangleType::Triangle
        }
    }

    /// Equivalent to `Header.readHasLeftSubtree(int)`.
    fn read_has_left_subtree(bits: i32) -> bool {
        bits & 0x02 == 0x02
    }

    /// Equivalent to `Header.readHasRightSubtree(int)`.
    fn read_has_right_subtree(bits: i32) -> bool {
        bits & 0x01 == 0x01
    }
}

/// A bounding box in the encoded integer space.
///
/// Equivalent to the fields `SpatialQuery.EncodedRectangle` exposes to the
/// shape doc-values reader, which uses one as a scratch box while walking the
/// tree. The full spatial logic of that class lives in
/// [`EncodedRectangle`](crate::document::EncodedRectangle); the reader needs
/// only the four bounds, so this port keeps them in a plain value type instead
/// of reusing a mutable scratch instance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncodedBounds {
    /// Smallest x.
    pub min_x: i32,
    /// Largest x.
    pub max_x: i32,
    /// Smallest y.
    pub min_y: i32,
    /// Largest y.
    pub max_y: i32,
}

// -----------------------------------------------------------------------------
// Tree construction
// -----------------------------------------------------------------------------

/// One node of the in-memory tessellation tree.
///
/// Equivalent to the private inner class `ShapeDocValues.TreeNode`.
///
/// **Divergence from Lucene 10.6.1.** Java links nodes with object references.
/// This port keeps them in an arena and links them with indices, which is the
/// standard Rust rendering of a mutable graph and changes nothing observable:
/// the traversal order, the pulled-up bounds and the computed byte sizes are
/// identical.
#[derive(Clone, Debug)]
struct TreeNode {
    triangle: DecodedTriangle,
    mid_x: f64,
    mid_y: f64,
    /// Units are encoded space; used **only** to compute the centroid in
    /// encoded space. Triangles are guaranteed counter-clockwise, so this is
    /// always positive unless the component is a point or a line.
    signed_area: f64,
    /// Units are encoded space; used **only** to compute the centroid in
    /// encoded space. Always positive unless the component is a point or a
    /// triangle.
    length: f64,
    highest_type: TriangleType,
    min_x: i32,
    max_x: i32,
    min_y: i32,
    max_y: i32,
    left: Option<usize>,
    right: Option<usize>,
    parent: Option<usize>,
    /// Header size is one byte; the remainder accumulates during construction.
    byte_size: i32,
}

impl TreeNode {
    /// Equivalent to `TreeNode(ShapeField.DecodedTriangle)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`] for a triangle whose type was
    /// never resolved, which Java reports as `invalid type [...] found`.
    fn new(t: DecodedTriangle, encoder: ShapeCoordinateSystem) -> Result<Self> {
        let min_x = t.a_x.min(t.b_x).min(t.c_x);
        let min_y = t.a_y.min(t.b_y).min(t.c_y);
        let max_x = t.a_x.max(t.b_x).max(t.c_x);
        let max_y = t.a_y.max(t.b_y).max(t.c_y);

        let ax = encoder.decode_x(t.a_x);
        let ay = encoder.decode_y(t.a_y);
        let (mid_x, mid_y, signed_area, length) = match t.triangle_type {
            TriangleType::Point => (ax, ay, 0.0, 0.0),
            TriangleType::Line => {
                let bx = encoder.decode_x(t.b_x);
                let by = encoder.decode_y(t.b_y);
                let length = java_math::hypot(ax - bx, ay - by);
                // Weighted by length.
                (
                    0.5 * (ax + bx) * length,
                    0.5 * (ay + by) * length,
                    0.0,
                    length,
                )
            }
            TriangleType::Triangle => {
                let bx = encoder.decode_x(t.b_x);
                let by = encoder.decode_y(t.b_y);
                let cx = encoder.decode_x(t.c_x);
                let cy = encoder.decode_y(t.c_y);
                let signed_area = (0.5 * ((bx - ax) * (cy - ay) - (cx - ax) * (by - ay))).abs();
                // Weighted by signed area.
                (
                    ((ax + bx + cx) / 3.0) * signed_area,
                    ((ay + by + cy) / 3.0) * signed_area,
                    signed_area,
                    0.0,
                )
            }
        };

        Ok(Self {
            triangle: t,
            mid_x,
            mid_y,
            signed_area,
            length,
            highest_type: t.triangle_type,
            min_x,
            max_x,
            min_y,
            max_y,
            left: None,
            right: None,
            parent: None,
            byte_size: 1,
        })
    }
}

/// Orders tree nodes on one axis while [`intro_select`] partitions them.
///
/// Equivalent to the `Comparator<TreeNode>` `ShapeDocValues.createTree` hands
/// to `ArrayUtil.select`: compare the minimum first, then the maximum, on the
/// axis the current tree level splits.
struct NodeSelector<'a> {
    order: &'a mut [usize],
    nodes: &'a [TreeNode],
    split_x: bool,
    pivot: usize,
}

impl NodeSelector<'_> {
    fn key(&self, index: usize) -> (i32, i32) {
        let node = &self.nodes[index];
        if self.split_x {
            (node.min_x, node.max_x)
        } else {
            (node.min_y, node.max_y)
        }
    }
}

impl PivotOps for NodeSelector<'_> {
    fn swap(&mut self, i: usize, j: usize) {
        self.order.swap(i, j);
    }

    fn set_pivot(&mut self, i: usize) {
        self.pivot = self.order[i];
    }

    fn compare_pivot(&mut self, j: usize) -> i32 {
        let left = self.key(self.pivot);
        let right = self.key(self.order[j]);
        match left.cmp(&right) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }
    }
}

/// Builds the tessellation tree and returns the nodes in depth-first order.
///
/// Equivalent to `ShapeDocValues.buildTree(List<DecodedTriangle>, List<TreeNode>)`,
/// which returns the root and fills the depth-first list; here the list is
/// returned and its first entry is the root, exactly as the writer assumes.
fn build_tree(
    tessellation: &[DecodedTriangle],
    encoder: ShapeCoordinateSystem,
) -> Result<(Vec<TreeNode>, Vec<usize>)> {
    // An empty list reaches `createTree(triangles, 0, -1, ...)`, whose `null`
    // root is dereferenced (`root.minY = minY`): the JVM's
    // `NullPointerException`.
    if tessellation.is_empty() {
        return Err(LuceneError::null_pointer());
    }

    let mut nodes = Vec::with_capacity(tessellation.len());
    let mut dfs = Vec::with_capacity(tessellation.len());

    if tessellation.len() == 1 {
        let t = tessellation[0];
        let mut node = TreeNode::new(t, encoder)?;
        match t.triangle_type {
            TriangleType::Line if node.length != 0.0 => {
                node.mid_x /= node.length;
                node.mid_y /= node.length;
            }
            TriangleType::Triangle if node.signed_area != 0.0 => {
                node.mid_x /= node.signed_area;
                node.mid_y /= node.signed_area;
            }
            _ => {}
        }
        node.highest_type = t.triangle_type;
        nodes.push(node);
        dfs.push(0);
        return Ok((nodes, dfs));
    }

    let mut min_y = i32::MAX;
    let mut min_x = i32::MAX;
    let mut max_y = i32::MIN;
    let mut max_x = i32::MIN;

    // Running statistics for the centroid.
    let mut total_signed_area = 0.0f64;
    let mut total_length = 0.0f64;
    let (mut num_x_pnt, mut num_y_pnt) = (0.0f64, 0.0f64);
    let (mut num_x_lin, mut num_y_lin) = (0.0f64, 0.0f64);
    let (mut num_x_ply, mut num_y_ply) = (0.0f64, 0.0f64);
    let mut highest_type = TriangleType::Point;

    for t in tessellation {
        let node = TreeNode::new(*t, encoder)?;
        min_y = min_y.min(node.min_y);
        min_x = min_x.min(node.min_x);
        max_y = max_y.max(node.max_y);
        max_x = max_x.max(node.max_x);

        // Non-zero if any component is a triangle.
        total_signed_area += node.signed_area;
        // Non-zero if any component is a line segment.
        total_length += node.length;
        match t.triangle_type {
            TriangleType::Point => {
                num_x_pnt += node.mid_x;
                num_y_pnt += node.mid_y;
            }
            TriangleType::Line => {
                if highest_type == TriangleType::Point {
                    highest_type = TriangleType::Line;
                }
                num_x_lin += node.mid_x;
                num_y_lin += node.mid_y;
            }
            TriangleType::Triangle => {
                if highest_type != TriangleType::Triangle {
                    highest_type = TriangleType::Triangle;
                }
                num_x_ply += node.mid_x;
                num_y_ply += node.mid_y;
            }
        }
        nodes.push(node);
    }

    let count = nodes.len();
    let mut order: Vec<usize> = (0..count).collect();
    let root = create_tree(
        &mut nodes,
        &mut order,
        0,
        count as isize - 1,
        false,
        None,
        &mut dfs,
    )
    .expect("INVARIANT: a non-empty tessellation always yields a root");

    // Pull up the minimum values for the root node so the bounding box is
    // consistent.
    nodes[root].min_y = min_y;
    nodes[root].min_x = min_x;
    // Set the highest dimensional type.
    nodes[root].highest_type = highest_type;

    // Compute the centroid values for the root node so the centroid is
    // consistent.
    match highest_type {
        TriangleType::Point => {
            nodes[root].mid_x = num_x_pnt / count as f64;
            nodes[root].mid_y = num_y_pnt / count as f64;
        }
        TriangleType::Line => {
            // The numerator is the sum of the segment midpoints times the
            // segment length; divide by the total length.
            nodes[root].mid_x = num_x_lin;
            nodes[root].mid_y = num_y_lin;
            if total_length != 0.0 {
                nodes[root].mid_x /= total_length;
                nodes[root].mid_y /= total_length;
            }
        }
        TriangleType::Triangle => {
            // The numerator is the sum of the triangle centroids times the
            // triangle signed area; divide by the total signed area.
            nodes[root].mid_x = num_x_ply;
            nodes[root].mid_y = num_y_ply;
            if total_signed_area != 0.0 {
                nodes[root].mid_x /= total_signed_area;
                nodes[root].mid_y /= total_signed_area;
            }
        }
    }

    Ok((nodes, dfs))
}

/// Equivalent to `ShapeDocValues.createTree(...)`.
fn create_tree(
    nodes: &mut Vec<TreeNode>,
    order: &mut Vec<usize>,
    low: isize,
    high: isize,
    split_x: bool,
    parent: Option<usize>,
    dfs: &mut Vec<usize>,
) -> Option<usize> {
    if low > high {
        return None;
    }
    // Add the midpoint.
    let mid = ((low as usize) + (high as usize)) >> 1;
    if low < high {
        let mut selector = NodeSelector {
            order,
            nodes,
            split_x,
            pivot: 0,
        };
        intro_select(&mut selector, low as usize, high as usize + 1, mid);
    }
    let new_node = order[mid];
    dfs.push(new_node);
    nodes[new_node].parent = parent;

    // Add the children.
    let left = create_tree(
        nodes,
        order,
        low,
        mid as isize - 1,
        !split_x,
        Some(new_node),
        dfs,
    );
    let right = create_tree(
        nodes,
        order,
        mid as isize + 1,
        high,
        !split_x,
        Some(new_node),
        dfs,
    );
    nodes[new_node].left = left;
    nodes[new_node].right = right;

    // Pull the child bounds up to this node.
    if let Some(left) = left {
        let (l_min_x, l_min_y, l_max_x, l_max_y) = {
            let n = &nodes[left];
            (n.min_x, n.min_y, n.max_x, n.max_y)
        };
        let n = &mut nodes[new_node];
        n.min_x = n.min_x.min(l_min_x);
        n.min_y = n.min_y.min(l_min_y);
        n.max_x = n.max_x.max(l_max_x);
        n.max_y = n.max_y.max(l_max_y);
    }
    if let Some(right) = right {
        let (r_min_x, r_min_y, r_max_x, r_max_y) = {
            let n = &nodes[right];
            (n.min_x, n.min_y, n.max_x, n.max_y)
        };
        let n = &mut nodes[new_node];
        n.min_x = n.min_x.min(r_min_x);
        n.min_y = n.min_y.min(r_min_y);
        n.max_x = n.max_x.max(r_max_x);
        n.max_y = n.max_y.max(r_max_y);
    }

    // Adjust the byte sizes based on the new parent bounding box.
    let (p_max_x, p_max_y) = (nodes[new_node].max_x, nodes[new_node].max_y);
    for child in [left, right].into_iter().flatten() {
        let extra = {
            let c = &nodes[child];
            // Bounding box size.
            v_long_size(i64::from(p_max_x) - i64::from(c.min_x))
                + v_long_size(i64::from(p_max_y) - i64::from(c.min_y))
                + v_long_size(i64::from(p_max_x) - i64::from(c.max_x))
                + v_long_size(i64::from(p_max_y) - i64::from(c.max_y))
                // Component size.
                + compute_component_size(c, p_max_x, p_max_y)
        };
        nodes[child].byte_size += extra;
        let child_size = nodes[child].byte_size;
        // Include the byte size, so the subtree can be skipped whole.
        nodes[new_node].byte_size += v_int_size(child_size) + child_size;
    }

    Some(new_node)
}

/// Equivalent to `ShapeDocValues.computeComponentSize(TreeNode, int, int)`.
fn compute_component_size(node: &TreeNode, max_x: i32, max_y: i32) -> i32 {
    let t = &node.triangle;
    let mut size = v_long_size(i64::from(max_x) - i64::from(t.a_x))
        + v_long_size(i64::from(max_y) - i64::from(t.a_y));
    if matches!(t.triangle_type, TriangleType::Line | TriangleType::Triangle) {
        size += v_long_size(i64::from(max_x) - i64::from(t.b_x))
            + v_long_size(i64::from(max_y) - i64::from(t.b_y));
    }
    if t.triangle_type == TriangleType::Triangle {
        size += v_long_size(i64::from(max_x) - i64::from(t.c_x))
            + v_long_size(i64::from(max_y) - i64::from(t.c_y));
    }
    size
}

// -----------------------------------------------------------------------------
// Writer
// -----------------------------------------------------------------------------

/// Serialises the depth-first node list.
///
/// Equivalent to the private inner class `ShapeDocValues.Writer`: its
/// constructor's `writeTree(dfsSerialized)`, and the returned value is
/// `Writer.getBytesRef()`, the bytes the writer produced.
fn write_tree(
    nodes: &[TreeNode],
    dfs: &[usize],
    encoder: ShapeCoordinateSystem,
) -> Result<BytesRef> {
    let mut output = crate::store::ByteBuffersDataOutput::new();
    // Write the encoding version.
    output.write_byte(VERSION)?;
    // Write the number of terms (triangles).
    output.write_v_int(dfs.len() as i32)?;
    // Write the root.
    let root = dfs[0];
    let r = &nodes[root];
    // Write the bounding box, converted to a variable long by translating it
    // into positive space.
    output.write_v_long(i64::from(r.min_x) - i64::from(i32::MIN))?;
    output.write_v_long(i64::from(r.max_x) - i64::from(i32::MIN))?;
    output.write_v_long(i64::from(r.min_y) - i64::from(i32::MIN))?;
    output.write_v_long(i64::from(r.max_y) - i64::from(i32::MIN))?;
    // Write the centroid.
    output.write_v_long(i64::from(encoder.encode_x(r.mid_x)?) - i64::from(i32::MIN))?;
    output.write_v_long(i64::from(encoder.encode_y(r.mid_y)?) - i64::from(i32::MIN))?;
    // Write the highest dimensional type.
    output.write_v_int(r.highest_type.ordinal())?;
    // Write the header.
    write_header(&mut output, r)?;
    // Write the component.
    write_component(&mut output, r, r.max_x, r.max_y)?;

    for &index in &dfs[1..] {
        write_node(&mut output, nodes, index)?;
    }

    Ok(BytesRef::new(output.to_array_copy()?))
}

/// Equivalent to `Writer.writeNode(TreeNode)`.
fn write_node(
    output: &mut crate::store::ByteBuffersDataOutput,
    nodes: &[TreeNode],
    index: usize,
) -> Result<()> {
    let node = &nodes[index];
    let parent = &nodes[node
        .parent
        .expect("INVARIANT: only the root has no parent, and it is written separately")];
    // Write the total subtree size.
    output.write_v_int(node.byte_size)?;
    // Write the bounds.
    write_bounds(output, node, parent)?;
    write_header(output, node)?;
    write_component(output, node, parent.max_x, parent.max_y)
}

/// Equivalent to the private `Writer.writeBounds(TreeNode)`: the node's
/// bounds as deltas from its parent's maxima.
fn write_bounds(
    output: &mut crate::store::ByteBuffersDataOutput,
    node: &TreeNode,
    parent: &TreeNode,
) -> Result<()> {
    output.write_v_long(i64::from(parent.max_x) - i64::from(node.min_x))?;
    output.write_v_long(i64::from(parent.max_y) - i64::from(node.min_y))?;
    output.write_v_long(i64::from(parent.max_x) - i64::from(node.max_x))?;
    output.write_v_long(i64::from(parent.max_y) - i64::from(node.max_y))?;
    Ok(())
}

/// Equivalent to `Writer.writeComponent(TreeNode, int, int)`.
fn write_component(
    output: &mut crate::store::ByteBuffersDataOutput,
    node: &TreeNode,
    p_max_x: i32,
    p_max_y: i32,
) -> Result<()> {
    let t = &node.triangle;
    output.write_v_long(i64::from(p_max_x) - i64::from(t.a_x))?;
    output.write_v_long(i64::from(p_max_y) - i64::from(t.a_y))?;
    if matches!(t.triangle_type, TriangleType::Line | TriangleType::Triangle) {
        output.write_v_long(i64::from(p_max_x) - i64::from(t.b_x))?;
        output.write_v_long(i64::from(p_max_y) - i64::from(t.b_y))?;
    }
    if t.triangle_type == TriangleType::Triangle {
        output.write_v_long(i64::from(p_max_x) - i64::from(t.c_x))?;
        output.write_v_long(i64::from(p_max_y) - i64::from(t.c_y))?;
    }
    Ok(())
}

/// Equivalent to `Writer.writeHeader(TreeNode)`.
fn write_header(output: &mut crate::store::ByteBuffersDataOutput, node: &TreeNode) -> Result<()> {
    let mut header = 0x00;
    // Left and right subtrees.
    if node.right.is_some() {
        header |= 0x01;
    }
    if node.left.is_some() {
        header |= 0x02;
    }
    // Type.
    match node.triangle.triangle_type {
        TriangleType::Point => header |= 0x04,
        TriangleType::Line => header |= 0x08,
        TriangleType::Triangle => {}
    }
    // Which edges belong to the original shape.
    if node.triangle.ab {
        header |= 0x10;
    }
    if node.triangle.bc {
        header |= 0x20;
    }
    if node.triangle.ca {
        header |= 0x40;
    }
    output.write_v_int(header)
}

/// Serialises a tessellation into the binary doc value that backs a
/// [`ShapeDocValues`].
///
/// Builds the balanced tree in depth-first order and hands it to the writer,
/// exactly as `ShapeDocValues.computeBinaryValue(List<DecodedTriangle>)` does.
///
/// Equivalent to the private
/// `org.apache.lucene.document.ShapeDocValues#computeBinaryValue`
/// (`ShapeDocValues.java:143-153`), including its `catch (IOException e) {
/// throw new RuntimeException("Internal error building LatLonShapeDocValues.
/// Got ", e); }`; an unchecked exception passes through unchanged.
fn compute_binary_value(
    tessellation: &[DecodedTriangle],
    encoder: ShapeCoordinateSystem,
) -> Result<BytesRef> {
    let build = || -> Result<BytesRef> {
        // dfs order serialization
        let (nodes, dfs) = build_tree(tessellation, encoder)?;
        write_tree(&nodes, &dfs, encoder)
    };
    build().map_err(|e| {
        if e.is_io_exception() {
            LuceneError::from(crate::error::LuceneErrorKind::Unchecked {
                class: "java.lang.RuntimeException",
                message: Some("Internal error building LatLonShapeDocValues. Got ".to_string()),
                cause: Some(Arc::new(e)),
            })
        } else {
            e
        }
    })
}

// -----------------------------------------------------------------------------
// ShapeDocValues
// -----------------------------------------------------------------------------

/// A shape stored as one binary doc value.
///
/// Equivalent to the abstract class `org.apache.lucene.document.ShapeDocValues`,
/// whose two concrete subclasses are
/// [`LatLonShapeDocValues`] and [`XYShapeDocValues`]. It cannot be built
/// without naming a coordinate system, because the centroid, the bounding box
/// and every relation are computed in decoded space.
///
/// Multi-geometries are *not* supported, exactly as in Java: an accurate
/// centroid needs the area of each original geometry, and a binary doc value
/// holds a single value per document.
///
/// **Divergence from Lucene 10.6.1.** Java splits the class in two: an
/// abstract base plus a per-coordinate-system subclass that supplies the
/// `Encoder` and materialises the centroid and bounding box as `Geometry`
/// objects. Rust has no implementation inheritance, so this type carries the
/// coordinate system as a value ([`ShapeCoordinateSystem`]) and the two
/// subclasses become thin wrappers that add the typed accessors. The bytes and
/// the relations are unchanged.
#[derive(Clone, Debug)]
pub struct ShapeDocValues {
    data: BytesRef,
    encoder: ShapeCoordinateSystem,
    number_of_terms: i32,
    bounding_box: EncodedBounds,
    centroid_x: i32,
    centroid_y: i32,
    highest_dimension: TriangleType,
}

impl ShapeDocValues {
    /// Creates a geometry query over shape doc values; in Lucene 10.6.1 there
    /// is none, so this always returns `None`.
    ///
    /// Equivalent to the static `ShapeDocValues#newGeometryQuery`
    /// (`ShapeDocValues.java:156-161`), whose body is `return null;` followed
    /// by a commented-out `ShapeDocValuesQuery` marked `TODO`. The arguments
    /// are accepted and ignored, as they are in Java, except the
    /// `Object... geometries` varargs, which has no Rust type and which Lucene
    /// never reads. Contrast
    /// [`ShapeDocValuesField::new_geometry_query`], which throws instead.
    pub fn new_geometry_query(_field: &str, _relation: QueryRelation) -> Option<Arc<dyn Query>> {
        None
    }

    /// Creates the value from a shape tessellation.
    ///
    /// Equivalent to `ShapeDocValues(List<ShapeField.DecodedTriangle>)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) for an empty tessellation or a
    /// centroid that falls outside the coordinate system, and the errors of
    /// [`Self::from_binary_value`] when the bytes just written cannot be read
    /// back — the same `ShapeComparator` construction and `catch`
    /// (`ShapeDocValues.java:72-81`).
    pub fn from_tessellation(
        tessellation: &[DecodedTriangle],
        encoder: ShapeCoordinateSystem,
    ) -> Result<Self> {
        let data = compute_binary_value(tessellation, encoder)?;
        Self::from_binary_value(data, encoder)
    }

    /// Creates the value from an already serialised representation.
    ///
    /// Equivalent to `ShapeDocValues(BytesRef)`.
    ///
    /// # Errors
    ///
    /// The constructor's reads sit in Java's `try { ... } catch (IOException e)
    /// { throw new IllegalArgumentException("unable to read binary shape doc
    /// value field. ", e); }` (`ShapeDocValues.java:83-92`), and any
    /// `IOException` they raise would be wrapped so, with it as the cause; but
    /// none of the failures they can raise is one, and each escapes unwrapped:
    /// [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) — the JVM's
    /// `ArrayIndexOutOfBoundsException` — when the value ends before its
    /// header does, [`LuceneErrorKind::Arithmetic`](crate::error::LuceneErrorKind::Arithmetic) when a coordinate read back
    /// does not fit an `int`: Java's `Math.toIntExact(data.readVLong() +
    /// Integer.MIN_VALUE)` (`ShapeDocValues.java:601-605, 692-693`) throwing
    /// `ArithmeticException("integer overflow")`, and
    /// [`LuceneErrorKind::CorruptIndex`](crate::error::LuceneErrorKind::CorruptIndex) for a dimension ordinal past the triangle
    /// types, where Java's `TYPE.values()[...]` throws
    /// `ArrayIndexOutOfBoundsException`.
    pub fn from_binary_value(data: BytesRef, encoder: ShapeCoordinateSystem) -> Result<Self> {
        // Equivalent to the `ShapeComparator(BytesRef)` constructor, which
        // reads the fixed header and then rewinds; the constructor catches
        // the `IOException` its reads throw.
        let wrap = |error: LuceneError| {
            if error.is_io_exception() {
                LuceneError::illegal_argument_with_cause(
                    "unable to read binary shape doc value field. ",
                    Arc::new(error),
                )
            } else {
                error
            }
        };
        let mut reader = SliceDataInput::new(data.slice());
        let version = reader.read_byte().map_err(wrap)?;
        // `assert this.version == VERSION` (`ShapeDocValues.java:689`): without
        // `-ea` Java reads on.
        debug_assert_eq!(version, VERSION);
        let number_of_terms = reader.read_v_int().map_err(wrap)?;
        let bounding_box = reader.read_bbox().map_err(wrap)?;
        let centroid_x = reader.read_translated().map_err(wrap)?;
        let centroid_y = reader.read_translated().map_err(wrap)?;
        let highest_dimension = TriangleType::from_ordinal(reader.read_v_int().map_err(wrap)?)?;
        Ok(Self {
            data,
            encoder,
            number_of_terms,
            bounding_box,
            centroid_x,
            centroid_y,
            highest_dimension,
        })
    }

    /// Returns the encoded doc-values field.
    ///
    /// Equivalent to `ShapeDocValues.binaryValue()`.
    pub fn binary_value(&self) -> &BytesRef {
        &self.data
    }

    /// Returns the coordinate system the shape was encoded in, which is this
    /// port's rendering of the encoder.
    ///
    /// Equivalent to `org.apache.lucene.document.ShapeDocValues#getEncoder`,
    /// abstract in Java and implemented by each subclass; here the choice is a
    /// stored [`ShapeCoordinateSystem`], so the base class can answer it.
    pub fn coordinate_system(&self) -> ShapeCoordinateSystem {
        self.encoder
    }

    /// Returns the number of terms (tessellated triangles) of this shape.
    ///
    /// Equivalent to `ShapeDocValues.numberOfTerms()`.
    pub fn number_of_terms(&self) -> i32 {
        self.number_of_terms
    }

    /// Returns the minimum x of the shape's bounding box.
    ///
    /// Equivalent to `ShapeDocValues.getEncodedMinX()`.
    pub fn get_encoded_min_x(&self) -> i32 {
        self.bounding_box.min_x
    }

    /// Returns the minimum y of the shape's bounding box.
    ///
    /// Equivalent to `ShapeDocValues.getEncodedMinY()`.
    pub fn get_encoded_min_y(&self) -> i32 {
        self.bounding_box.min_y
    }

    /// Returns the maximum x of the shape's bounding box.
    ///
    /// Equivalent to `ShapeDocValues.getEncodedMaxX()`.
    pub fn get_encoded_max_x(&self) -> i32 {
        self.bounding_box.max_x
    }

    /// Returns the maximum y of the shape's bounding box.
    ///
    /// Equivalent to `ShapeDocValues.getEncodedMaxY()`.
    pub fn get_encoded_max_y(&self) -> i32 {
        self.bounding_box.max_y
    }

    /// Returns the encoded x centroid of the geometry.
    ///
    /// Equivalent to `ShapeDocValues.getEncodedCentroidX()`.
    pub fn get_encoded_centroid_x(&self) -> i32 {
        self.centroid_x
    }

    /// Returns the encoded y centroid of the geometry.
    ///
    /// Equivalent to `ShapeDocValues.getEncodedCentroidY()`.
    pub fn get_encoded_centroid_y(&self) -> i32 {
        self.centroid_y
    }

    /// Returns the highest dimensional type of the geometry, which is what the
    /// centroid computation is based on.
    ///
    /// Equivalent to `ShapeDocValues.getHighestDimension()`.
    pub fn get_highest_dimension(&self) -> TriangleType {
        self.highest_dimension
    }

    /// Computes the shape's centroid in decoded space.
    ///
    /// Equivalent to `org.apache.lucene.document.ShapeDocValues#computeCentroid`,
    /// which is abstract in Java: `LatLonShapeDocValues` builds a
    /// [`Point`] and `XYShapeDocValues` an [`XYPoint`]. Because this port
    /// stores the coordinate system instead of subclassing, the choice is a
    /// match on it and the result is boxed, as Java's declared `Geometry`
    /// return type is.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when the decoded centroid is
    /// not a valid point of its coordinate system, which the Java constructors
    /// also reject.
    pub fn compute_centroid(&self) -> Result<Box<dyn Geometry>> {
        let encoder = self.coordinate_system();
        match encoder {
            ShapeCoordinateSystem::Geographic => Ok(Box::new(Point::new(
                encoder.decode_y(self.get_encoded_centroid_y()),
                encoder.decode_x(self.get_encoded_centroid_x()),
            )?)),
            ShapeCoordinateSystem::Cartesian => Ok(Box::new(XYPoint::new(
                encoder.decode_x(self.get_encoded_centroid_x()) as f32,
                encoder.decode_y(self.get_encoded_centroid_y()) as f32,
            )?)),
        }
    }

    /// Computes the shape's bounding box in decoded space.
    ///
    /// Equivalent to
    /// `org.apache.lucene.document.ShapeDocValues#computeBoundingBox`, abstract
    /// in Java for the same reason as
    /// [`compute_centroid`](Self::compute_centroid).
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when the decoded bounds are not
    /// a valid rectangle of their coordinate system.
    pub fn compute_bounding_box(&self) -> Result<Box<dyn Geometry>> {
        let encoder = self.coordinate_system();
        match encoder {
            ShapeCoordinateSystem::Geographic => Ok(Box::new(Rectangle::new(
                encoder.decode_y(self.get_encoded_min_y()),
                encoder.decode_y(self.get_encoded_max_y()),
                encoder.decode_x(self.get_encoded_min_x()),
                encoder.decode_x(self.get_encoded_max_x()),
            )?)),
            ShapeCoordinateSystem::Cartesian => Ok(Box::new(XYRectangle::new(
                encoder.decode_x(self.get_encoded_min_x()) as f32,
                encoder.decode_x(self.get_encoded_max_x()) as f32,
                encoder.decode_y(self.get_encoded_min_y()) as f32,
                encoder.decode_y(self.get_encoded_max_y()) as f32,
            )?)),
        }
    }

    /// Computes the relation of `component` with this shape, walking the
    /// serialised tessellation tree.
    ///
    /// Equivalent to `ShapeDocValues.relate(Component2D)`, which delegates to
    /// `ShapeComparator.relate(Component2D)`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::CorruptIndex`](crate::error::LuceneErrorKind::CorruptIndex) when the serialised tree is
    /// malformed.
    pub fn relate(&self, component: &dyn Component2D) -> Result<Relation> {
        let mut reader = SliceDataInput::new(self.data.slice());
        let result = self.relate_root(&mut reader, component);
        reader.rewind();
        result
    }

    /// The body of `ShapeComparator.relate(Component2D)`: the entry point at the
    /// root of the binary tree.
    fn relate_root(
        &self,
        reader: &mut SliceDataInput<'_>,
        query: &dyn Component2D,
    ) -> Result<Relation> {
        // Skip the version.
        reader.read_byte()?;
        // Skip the number of terms.
        reader.read_v_int()?;
        // Read the bounding box.
        let bbox = reader.read_bbox()?;
        let t_min_x = bbox.min_x;
        let t_max_x = bbox.max_x;
        let t_max_y = bbox.max_y;

        // Relate the query to the shape's bounding box.
        let r = query.relate(
            self.encoder.decode_x(bbox.min_x),
            self.encoder.decode_x(bbox.max_x),
            self.encoder.decode_y(bbox.min_y),
            self.encoder.decode_y(bbox.max_y),
        );
        if r != Relation::CellCrossesQuery {
            return Ok(r);
        }

        // Traverse the tessellation tree; skip the centroid and the highest
        // dimension.
        reader.read_v_long()?;
        reader.read_v_long()?;
        reader.read_v_int()?;
        // Read the header.
        let header_bits = reader.read_v_int()?;
        let x = reader.read_delta_from(t_max_x)?;
        // Relate the component.
        if self.relate_component(
            reader,
            Header::read_type(header_bits),
            t_max_x,
            t_max_y,
            self.encoder.decode_x(x),
            query,
        )? == Relation::CellCrossesQuery
        {
            return Ok(Relation::CellCrossesQuery);
        }
        let mut r = Relation::CellOutsideQuery;

        // Recurse into the left subtree.
        if Header::read_has_left_subtree(header_bits) {
            let size = reader.read_v_int()?;
            r = self.relate_node(reader, query, false, t_max_x, t_max_y, size)?;
            if r == Relation::CellCrossesQuery {
                return Ok(Relation::CellCrossesQuery);
            }
        }
        // Recurse into the right subtree.
        if Header::read_has_right_subtree(header_bits)
            && query.get_max_x() >= self.encoder.decode_x(t_min_x)
        {
            let size = reader.read_v_int()?;
            r = self.relate_node(reader, query, false, t_max_x, t_max_y, size)?;
            if r == Relation::CellCrossesQuery {
                return Ok(Relation::CellCrossesQuery);
            }
        }
        Ok(r)
    }

    /// Equivalent to the recursive
    /// `ShapeComparator.relate(Component2D, boolean, int, int, int)`.
    fn relate_node(
        &self,
        reader: &mut SliceDataInput<'_>,
        query: &dyn Component2D,
        split_x: bool,
        p_max_x: i32,
        p_max_y: i32,
        mut node_size: i32,
    ) -> Result<Relation> {
        // Mark the position, because the bounds and the header must be
        // subtracted from the node's byte size.
        let pre_pos = reader.position();
        let t_min_x = reader.read_delta_from(p_max_x)?;
        let t_min_y = reader.read_delta_from(p_max_y)?;
        let t_max_x = reader.read_delta_from(p_max_x)?;
        let t_max_y = reader.read_delta_from(p_max_y)?;
        let header_bits = reader.read_v_int()?;
        node_size -= (reader.position() - pre_pos) as i32;

        // Base case: the query is disjoint from this subtree.
        if query.get_min_x() > self.encoder.decode_x(t_max_x)
            || query.get_min_y() > self.encoder.decode_y(t_max_y)
        {
            reader.skip_bytes(i64::from(node_size))?;
            return Ok(Relation::CellOutsideQuery);
        }

        let x = reader.read_delta_from(p_max_x)?;
        if self.relate_component(
            reader,
            Header::read_type(header_bits),
            p_max_x,
            p_max_y,
            self.encoder.decode_x(x),
            query,
        )? == Relation::CellCrossesQuery
        {
            return Ok(Relation::CellCrossesQuery);
        }

        // Traverse the left subtree.
        if Header::read_has_left_subtree(header_bits) {
            let size = reader.read_v_int()?;
            if self.relate_node(reader, query, !split_x, t_max_x, t_max_y, size)?
                == Relation::CellCrossesQuery
            {
                return Ok(Relation::CellCrossesQuery);
            }
        }

        // Traverse the right subtree.
        if Header::read_has_right_subtree(header_bits) {
            let size = reader.read_v_int()?;
            if (!split_x && query.get_max_y() >= self.encoder.decode_y(t_min_y))
                || (split_x && query.get_max_x() >= self.encoder.decode_x(t_min_x))
            {
                if self.relate_node(reader, query, !split_x, t_max_x, t_max_y, size)?
                    == Relation::CellCrossesQuery
                {
                    return Ok(Relation::CellCrossesQuery);
                }
            } else {
                // Skip the subtree when its bounding box cannot match.
                reader.skip_bytes(i64::from(size))?;
            }
        }
        Ok(Relation::CellOutsideQuery)
    }

    /// Equivalent to
    /// `ShapeComparator.relateComponent(TYPE, EncodedRectangle, int, int, double, Component2D)`.
    ///
    /// Java threads a scratch `EncodedRectangle` through this call and its three
    /// callees; none of them reads it, so this port drops the parameter.
    fn relate_component(
        &self,
        reader: &mut SliceDataInput<'_>,
        triangle_type: TriangleType,
        p_max_x: i32,
        p_max_y: i32,
        ax: f64,
        query: &dyn Component2D,
    ) -> Result<Relation> {
        let crosses = match triangle_type {
            TriangleType::Point => {
                // `ShapeComparator.relatePoint`.
                let y = reader.read_delta_from(p_max_y)?;
                query.contains(ax, self.encoder.decode_y(y))
            }
            TriangleType::Line => {
                // `ShapeComparator.relateLine`.
                let ay = reader.read_delta_from(p_max_y)?;
                let bx = self.encoder.decode_x(reader.read_delta_from(p_max_x)?);
                let by = reader.read_delta_from(p_max_y)?;
                query.intersects_line_bbox(
                    ax,
                    self.encoder.decode_y(ay),
                    bx,
                    self.encoder.decode_y(by),
                )
            }
            TriangleType::Triangle => {
                // `ShapeComparator.relateTriangle`.
                let ay = reader.read_delta_from(p_max_y)?;
                let bx = self.encoder.decode_x(reader.read_delta_from(p_max_x)?);
                let by = reader.read_delta_from(p_max_y)?;
                let cx = self.encoder.decode_x(reader.read_delta_from(p_max_x)?);
                let cy = reader.read_delta_from(p_max_y)?;
                query.intersects_triangle_bbox(
                    ax,
                    self.encoder.decode_y(ay),
                    bx,
                    self.encoder.decode_y(by),
                    cx,
                    self.encoder.decode_y(cy),
                )
            }
        };
        Ok(if crosses {
            Relation::CellCrossesQuery
        } else {
            Relation::CellOutsideQuery
        })
    }
}

/// The geographic [`ShapeDocValues`].
///
/// Equivalent to `org.apache.lucene.document.LatLonShapeDocValues`. Instances
/// come from the factory methods of [`LatLonShape`](crate::document::LatLonShape).
#[derive(Clone, Debug)]
pub struct LatLonShapeDocValues {
    inner: ShapeDocValues,
}

impl LatLonShapeDocValues {
    /// Creates the value from a tessellation.
    ///
    /// Equivalent to `LatLonShapeDocValues(List<ShapeField.DecodedTriangle>)`.
    ///
    /// # Errors
    ///
    /// As [`ShapeDocValues::from_tessellation`].
    pub fn from_tessellation(tessellation: &[DecodedTriangle]) -> Result<Self> {
        Ok(Self {
            inner: ShapeDocValues::from_tessellation(
                tessellation,
                ShapeCoordinateSystem::Geographic,
            )?,
        })
    }

    /// Creates the value from an already serialised representation.
    ///
    /// Equivalent to `LatLonShapeDocValues(BytesRef)`.
    ///
    /// # Errors
    ///
    /// As [`ShapeDocValues::from_binary_value`].
    pub fn from_binary_value(binary_value: BytesRef) -> Result<Self> {
        Ok(Self {
            inner: ShapeDocValues::from_binary_value(
                binary_value,
                ShapeCoordinateSystem::Geographic,
            )?,
        })
    }

    /// Returns the untyped value.
    pub fn shape_doc_values(&self) -> &ShapeDocValues {
        &self.inner
    }

    /// Returns the geographic coordinate system, this port's rendering of the
    /// encoder every geographic shape doc value is encoded with.
    ///
    /// Equivalent to
    /// `org.apache.lucene.document.LatLonShapeDocValues#getEncoder`, which
    /// returns a stateless `Encoder` backed by `GeoEncodingUtils`.
    pub fn coordinate_system(&self) -> ShapeCoordinateSystem {
        ShapeCoordinateSystem::Geographic
    }

    /// Returns the shape's centroid.
    ///
    /// Equivalent to `LatLonShapeDocValues.getCentroid()`, which returns the
    /// `Point` `computeCentroid()` built.
    ///
    /// # Errors
    ///
    /// As [`Self::compute_centroid`].
    pub fn get_centroid(&self) -> Result<Point> {
        self.compute_centroid()
    }

    /// Builds the shape's centroid from its encoded coordinates.
    ///
    /// Equivalent to
    /// `org.apache.lucene.document.LatLonShapeDocValues#computeCentroid`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when the decoded centroid is
    /// not a valid latitude/longitude pair, which `new Point(...)` rejects.
    pub fn compute_centroid(&self) -> Result<Point> {
        let encoder = self.coordinate_system();
        Point::new(
            encoder.decode_y(self.inner.get_encoded_centroid_y()),
            encoder.decode_x(self.inner.get_encoded_centroid_x()),
        )
    }

    /// Returns the shape's bounding box.
    ///
    /// Equivalent to `LatLonShapeDocValues.getBoundingBox()`.
    ///
    /// # Errors
    ///
    /// As [`Self::compute_bounding_box`].
    pub fn get_bounding_box(&self) -> Result<Rectangle> {
        self.compute_bounding_box()
    }

    /// Builds the shape's bounding box from its encoded bounds.
    ///
    /// Equivalent to
    /// `org.apache.lucene.document.LatLonShapeDocValues#computeBoundingBox`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when the decoded bounds are not
    /// a valid rectangle, which `new Rectangle(...)` rejects.
    pub fn compute_bounding_box(&self) -> Result<Rectangle> {
        let encoder = self.coordinate_system();
        Rectangle::new(
            encoder.decode_y(self.inner.get_encoded_min_y()),
            encoder.decode_y(self.inner.get_encoded_max_y()),
            encoder.decode_x(self.inner.get_encoded_min_x()),
            encoder.decode_x(self.inner.get_encoded_max_x()),
        )
    }
}

/// The cartesian [`ShapeDocValues`].
///
/// Equivalent to `org.apache.lucene.document.XYShapeDocValues`. Instances come
/// from the factory methods of [`XYShape`](crate::document::XYShape).
#[derive(Clone, Debug)]
pub struct XYShapeDocValues {
    inner: ShapeDocValues,
}

impl XYShapeDocValues {
    /// Creates the value from a tessellation.
    ///
    /// Equivalent to `XYShapeDocValues(List<ShapeField.DecodedTriangle>)`.
    ///
    /// # Errors
    ///
    /// As [`ShapeDocValues::from_tessellation`].
    pub fn from_tessellation(tessellation: &[DecodedTriangle]) -> Result<Self> {
        Ok(Self {
            inner: ShapeDocValues::from_tessellation(
                tessellation,
                ShapeCoordinateSystem::Cartesian,
            )?,
        })
    }

    /// Creates the value from an already serialised representation.
    ///
    /// Equivalent to `XYShapeDocValues(BytesRef)`.
    ///
    /// # Errors
    ///
    /// As [`ShapeDocValues::from_binary_value`].
    pub fn from_binary_value(binary_value: BytesRef) -> Result<Self> {
        Ok(Self {
            inner: ShapeDocValues::from_binary_value(
                binary_value,
                ShapeCoordinateSystem::Cartesian,
            )?,
        })
    }

    /// Returns the untyped value.
    pub fn shape_doc_values(&self) -> &ShapeDocValues {
        &self.inner
    }

    /// Returns the cartesian coordinate system, this port's rendering of the
    /// encoder every cartesian shape doc value is encoded with.
    ///
    /// Equivalent to `org.apache.lucene.document.XYShapeDocValues#getEncoder`,
    /// which returns a stateless `Encoder` backed by `XYEncodingUtils`.
    pub fn coordinate_system(&self) -> ShapeCoordinateSystem {
        ShapeCoordinateSystem::Cartesian
    }

    /// Returns the shape's centroid.
    ///
    /// Equivalent to `XYShapeDocValues.getCentroid()`.
    ///
    /// # Errors
    ///
    /// As [`Self::compute_centroid`].
    pub fn get_centroid(&self) -> Result<XYPoint> {
        self.compute_centroid()
    }

    /// Builds the shape's centroid from its encoded coordinates.
    ///
    /// Equivalent to
    /// `org.apache.lucene.document.XYShapeDocValues#computeCentroid`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when the decoded centroid is
    /// not finite, which `new XYPoint(...)` rejects.
    pub fn compute_centroid(&self) -> Result<XYPoint> {
        let encoder = self.coordinate_system();
        XYPoint::new(
            encoder.decode_x(self.inner.get_encoded_centroid_x()) as f32,
            encoder.decode_y(self.inner.get_encoded_centroid_y()) as f32,
        )
    }

    /// Returns the shape's bounding box.
    ///
    /// Equivalent to `XYShapeDocValues.getBoundingBox()`.
    ///
    /// # Errors
    ///
    /// As [`Self::compute_bounding_box`].
    pub fn get_bounding_box(&self) -> Result<XYRectangle> {
        self.compute_bounding_box()
    }

    /// Builds the shape's bounding box from its encoded bounds.
    ///
    /// Equivalent to
    /// `org.apache.lucene.document.XYShapeDocValues#computeBoundingBox`.
    ///
    /// # Errors
    ///
    /// Returns [`LuceneErrorKind::IllegalArgument`](crate::error::LuceneErrorKind::IllegalArgument) when the decoded bounds are not
    /// a valid rectangle, which `new XYRectangle(...)` rejects.
    pub fn compute_bounding_box(&self) -> Result<XYRectangle> {
        let encoder = self.coordinate_system();
        XYRectangle::new(
            encoder.decode_x(self.inner.get_encoded_min_x()) as f32,
            encoder.decode_x(self.inner.get_encoded_max_x()) as f32,
            encoder.decode_y(self.inner.get_encoded_min_y()) as f32,
            encoder.decode_y(self.inner.get_encoded_max_y()) as f32,
        )
    }
}

// -----------------------------------------------------------------------------
// ShapeDocValuesField
// -----------------------------------------------------------------------------

/// Returns the one frozen type every shape doc-values field uses: binary doc
/// values with norms omitted.
///
/// Equivalent to the static `ShapeDocValuesField.FIELD_TYPE`
/// (`ShapeDocValuesField.java:46-52`), which every `LatLonShapeDocValuesField`
/// and `XYShapeDocValuesField` shares. Every field holds the one shared
/// object, as Java's fields do.
pub fn shape_doc_values_field_type() -> &'static FieldType {
    shape_doc_values_field_type_shared()
}

/// The one shared object behind [`shape_doc_values_field_type`], which every
/// field of the kind holds, as Java's fields hold the one static `FieldType`.
fn shape_doc_values_field_type_shared() -> &'static Arc<FieldType> {
    static TYPE: std::sync::OnceLock<Arc<FieldType>> = std::sync::OnceLock::new();
    TYPE.get_or_init(|| {
        let ft = FieldType::new();
        ft.set_doc_values_type(DocValuesType::BINARY)
            .expect("INVARIANT: a new type is mutable");
        ft.set_omit_norms(true)
            .expect("INVARIANT: a new type is mutable");
        ft.freeze();
        Arc::new(ft)
    })
}

/// A shape as an indexable doc-values field.
///
/// Equivalent to the abstract class
/// `org.apache.lucene.document.ShapeDocValuesField`, whose two concrete
/// subclasses are [`LatLonShapeDocValuesField`] and [`XYShapeDocValuesField`].
///
/// **Divergence from Lucene 10.6.1.** Java's class extends `Field` and leaves
/// the centroid, the bounding box and the coordinate decoding abstract. Rust
/// has no implementation inheritance, so this type holds the shared state and
/// the shared behaviour, and the two subclasses wrap it and add the typed
/// accessors.
#[derive(Clone, Debug)]
pub struct ShapeDocValuesField {
    name: String,
    /// The one static `FieldType` every Java instance references, shared.
    field_type: Arc<FieldType>,
    shape_doc_values: ShapeDocValues,
}

impl std::fmt::Display for ShapeDocValuesField {
    /// `ShapeDocValuesField` extends `Field` and overrides no `toString()`, so
    /// the inherited `Field.toString()` applies. Measured against
    /// `lucene-core-10.5.0.jar`, where a line's doc-values field renders as
    /// `docValuesType=BINARY<shape:[0 1 c1 ad …]>`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        crate::document::field_to_string(
            f,
            &self.field_type,
            &self.name,
            &crate::document::bytes_ref_to_string(self.shape_doc_values.binary_value().slice()),
        )
    }
}

impl ShapeDocValuesField {
    /// Creates the field.
    ///
    /// Equivalent to `ShapeDocValuesField(String, ShapeDocValues)`.
    ///
    /// # Errors
    ///
    /// Never returns an error: the shared type is built once, infallibly.
    pub fn new(name: impl Into<String>, shape_doc_values: ShapeDocValues) -> Result<Self> {
        Ok(Self {
            name: name.into(),
            field_type: Arc::clone(shape_doc_values_field_type_shared()),
            shape_doc_values,
        })
    }

    /// Returns the field's name.
    ///
    /// Equivalent to `ShapeDocValuesField.name()`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the field's type.
    ///
    /// Equivalent to `ShapeDocValuesField.fieldType()`.
    pub fn field_type(&self) -> &FieldType {
        &self.field_type
    }

    /// Returns the shape.
    pub fn shape_doc_values(&self) -> &ShapeDocValues {
        &self.shape_doc_values
    }

    /// Returns the stored bytes.
    ///
    /// Equivalent to the `fieldsData` a `ShapeDocValuesField` is constructed
    /// with, which is `shapeDocValues.binaryValue()`.
    pub fn binary_value(&self) -> &BytesRef {
        self.shape_doc_values.binary_value()
    }

    /// Returns the number of terms (tessellated triangles) of this shape.
    ///
    /// Equivalent to `ShapeDocValuesField.numberOfTerms()`.
    pub fn number_of_terms(&self) -> i32 {
        self.shape_doc_values.number_of_terms()
    }

    /// Returns the highest dimensional type of the geometry.
    ///
    /// Equivalent to `ShapeDocValuesField.getHighestDimensionType()`.
    pub fn get_highest_dimension_type(&self) -> TriangleType {
        self.shape_doc_values.get_highest_dimension()
    }

    /// Refuses to build a geometry query over shape doc values.
    ///
    /// Equivalent to the static `ShapeDocValuesField.newGeometryQuery`, which
    /// throws `IllegalStateException` because the general geometry query has
    /// not been written yet. The two bounding-box doc-values queries that *do*
    /// exist are
    /// [`LatLonShapeDocValuesQuery`](crate::document::LatLonShapeDocValuesQuery)
    /// and [`XYShapeDocValuesQuery`](crate::document::XYShapeDocValuesQuery).
    ///
    /// # Errors
    ///
    /// Always returns [`LuceneErrorKind::IllegalState`](crate::error::LuceneErrorKind::IllegalState).
    pub fn new_geometry_query(field: &str) -> Result<()> {
        Err(LuceneError::illegal_state(format!(
            "geometry queries not yet supported on shape doc values for field [{field}]"
        )))
    }
}

/// Implements the accessors every shape doc-values field shares.
macro_rules! shape_doc_values_field_delegates {
    ($name:ident, $equiv:literal) => {
        impl std::fmt::Display for $name {
            /// Extends `ShapeDocValuesField`, which extends `Field`, and
            /// overrides no `toString()`; the whole rendering is the inherited
            /// `Field.toString()`.
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                std::fmt::Display::fmt(&self.inner, f)
            }
        }

        impl $name {
            /// Returns the field's name.
            pub fn name(&self) -> &str {
                self.inner.name()
            }

            /// Returns the field's type.
            pub fn field_type(&self) -> &FieldType {
                self.inner.field_type()
            }

            /// Returns the stored bytes.
            pub fn binary_value(&self) -> &BytesRef {
                self.inner.binary_value()
            }

            /// Returns the number of terms (tessellated triangles).
            pub fn number_of_terms(&self) -> i32 {
                self.inner.number_of_terms()
            }

            /// Returns the highest dimensional type of the geometry.
            pub fn get_highest_dimension_type(&self) -> TriangleType {
                self.inner.get_highest_dimension_type()
            }

            /// Returns this field as an untyped [`ShapeDocValuesField`].
            pub fn as_shape_doc_values_field(&self) -> &ShapeDocValuesField {
                &self.inner
            }
        }

        impl IndexableField for $name {
            fn name(&self) -> &str {
                self.inner.name()
            }

            fn field_type(&self) -> &dyn IndexableFieldType {
                self.inner.field_type()
            }

            fn token_stream(
                &self,
                _analyzer: Option<&dyn crate::analysis::Analyzer>,
                _reuse: &mut Option<Box<dyn crate::analysis::TokenStream>>,
            ) -> Result<Box<dyn crate::analysis::TokenStream>> {
                // Java answers `null`: token streams are not supported, and the
                // field is never inverted because its `indexOptions` is `NONE`.
                Ok(Box::new(
                    crate::analysis::StringTokenStream::new(String::new())
                        .expect("INVARIANT: an empty StringTokenStream is always well formed"),
                ))
            }

            fn binary_value(&self) -> Option<BytesRef> {
                Some(self.inner.binary_value().clone())
            }

            fn string_value(&self) -> Option<String> {
                // There is currently no string representation for a shape
                // doc-values field; Java's `stringValue()` answers `null`.
                let _ = $equiv;
                None
            }

            fn reader_value(&self) -> Option<crate::document::SharedReader> {
                None
            }

            fn numeric_value(&self) -> Option<crate::document::NumericValue> {
                None
            }

            fn stored_value(&self) -> Result<Option<crate::document::StoredValue>> {
                Ok(None)
            }

            fn invertable_type(&self) -> Option<crate::document::InvertableType> {
                None
            }
        }
    };
}

/// The geographic [`ShapeDocValuesField`].
///
/// Equivalent to `org.apache.lucene.document.LatLonShapeDocValuesField`. Build
/// one through the `create_doc_value_field_*` factories of
/// [`LatLonShape`](crate::document::LatLonShape).
///
/// **Warning:** like [`LatLonShape`](crate::document::LatLonShape), vertex
/// values are indexed with some loss of precision from the original `f64`
/// values.
#[derive(Clone, Debug)]
pub struct LatLonShapeDocValuesField {
    inner: ShapeDocValuesField,
    shape: LatLonShapeDocValues,
}

impl LatLonShapeDocValuesField {
    /// Creates the field from a pre-tessellated geometry.
    ///
    /// Equivalent to
    /// `LatLonShapeDocValuesField(String, List<ShapeField.DecodedTriangle>)`.
    ///
    /// # Errors
    ///
    /// As [`LatLonShapeDocValues::from_tessellation`].
    pub fn from_tessellation(
        name: impl Into<String>,
        tessellation: &[DecodedTriangle],
    ) -> Result<Self> {
        let shape = LatLonShapeDocValues::from_tessellation(tessellation)?;
        Ok(Self {
            inner: ShapeDocValuesField::new(name, shape.shape_doc_values().clone())?,
            shape,
        })
    }

    /// Creates the field from an already serialised value.
    ///
    /// Equivalent to `LatLonShapeDocValuesField(String, BytesRef)`.
    ///
    /// # Errors
    ///
    /// As [`LatLonShapeDocValues::from_binary_value`].
    pub fn from_binary_value(name: impl Into<String>, binary_value: BytesRef) -> Result<Self> {
        let shape = LatLonShapeDocValues::from_binary_value(binary_value)?;
        Ok(Self {
            inner: ShapeDocValuesField::new(name, shape.shape_doc_values().clone())?,
            shape,
        })
    }

    /// Returns the shape this field carries.
    pub fn shape(&self) -> &LatLonShapeDocValues {
        &self.shape
    }

    /// Returns the centroid of the geometry.
    ///
    /// Equivalent to `LatLonShapeDocValuesField.getCentroid()`.
    ///
    /// # Errors
    ///
    /// As [`LatLonShapeDocValues::get_centroid`].
    pub fn get_centroid(&self) -> Result<Point> {
        self.shape.get_centroid()
    }

    /// Returns the bounding box of the geometry.
    ///
    /// Equivalent to `LatLonShapeDocValuesField.getBoundingBox()`.
    ///
    /// # Errors
    ///
    /// As [`LatLonShapeDocValues::get_bounding_box`].
    pub fn get_bounding_box(&self) -> Result<Rectangle> {
        self.shape.get_bounding_box()
    }

    /// Decodes an x coordinate from encoded space.
    ///
    /// Equivalent to `LatLonShapeDocValuesField.decodeX(int)`.
    pub fn decode_x(encoded: i32) -> f64 {
        GeoEncodingUtils::decode_longitude(encoded)
    }

    /// Decodes a y coordinate from encoded space.
    ///
    /// Equivalent to `LatLonShapeDocValuesField.decodeY(int)`.
    pub fn decode_y(encoded: i32) -> f64 {
        GeoEncodingUtils::decode_latitude(encoded)
    }
}

shape_doc_values_field_delegates!(
    LatLonShapeDocValuesField,
    "org.apache.lucene.document.LatLonShapeDocValuesField"
);

/// The cartesian [`ShapeDocValuesField`].
///
/// Equivalent to `org.apache.lucene.document.XYShapeDocValuesField`. Build one
/// through the `create_doc_value_field_*` factories of
/// [`XYShape`](crate::document::XYShape).
#[derive(Clone, Debug)]
pub struct XYShapeDocValuesField {
    inner: ShapeDocValuesField,
    shape: XYShapeDocValues,
}

impl XYShapeDocValuesField {
    /// Creates the field from a pre-tessellated geometry.
    ///
    /// Equivalent to
    /// `XYShapeDocValuesField(String, List<ShapeField.DecodedTriangle>)`.
    ///
    /// # Errors
    ///
    /// As [`XYShapeDocValues::from_tessellation`].
    pub fn from_tessellation(
        name: impl Into<String>,
        tessellation: &[DecodedTriangle],
    ) -> Result<Self> {
        let shape = XYShapeDocValues::from_tessellation(tessellation)?;
        Ok(Self {
            inner: ShapeDocValuesField::new(name, shape.shape_doc_values().clone())?,
            shape,
        })
    }

    /// Creates the field from an already serialised value.
    ///
    /// Equivalent to `XYShapeDocValuesField(String, BytesRef)`.
    ///
    /// # Errors
    ///
    /// As [`XYShapeDocValues::from_binary_value`].
    pub fn from_binary_value(name: impl Into<String>, binary_value: BytesRef) -> Result<Self> {
        let shape = XYShapeDocValues::from_binary_value(binary_value)?;
        Ok(Self {
            inner: ShapeDocValuesField::new(name, shape.shape_doc_values().clone())?,
            shape,
        })
    }

    /// Returns the shape this field carries.
    pub fn shape(&self) -> &XYShapeDocValues {
        &self.shape
    }

    /// Returns the centroid of the geometry.
    ///
    /// Equivalent to `XYShapeDocValuesField.getCentroid()`.
    ///
    /// # Errors
    ///
    /// As [`XYShapeDocValues::get_centroid`].
    pub fn get_centroid(&self) -> Result<XYPoint> {
        self.shape.get_centroid()
    }

    /// Returns the bounding box of the geometry.
    ///
    /// Equivalent to `XYShapeDocValuesField.getBoundingBox()`.
    ///
    /// # Errors
    ///
    /// As [`XYShapeDocValues::get_bounding_box`].
    pub fn get_bounding_box(&self) -> Result<XYRectangle> {
        self.shape.get_bounding_box()
    }

    /// Decodes an x coordinate from encoded space.
    ///
    /// Equivalent to `XYShapeDocValuesField.decodeX(int)`.
    pub fn decode_x(encoded: i32) -> f64 {
        XYEncodingUtils::decode(encoded) as f64
    }

    /// Decodes a y coordinate from encoded space.
    ///
    /// Equivalent to `XYShapeDocValuesField.decodeY(int)`.
    pub fn decode_y(encoded: i32) -> f64 {
        XYEncodingUtils::decode(encoded) as f64
    }
}

shape_doc_values_field_delegates!(
    XYShapeDocValuesField,
    "org.apache.lucene.document.XYShapeDocValuesField"
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::LuceneErrorKind;

    /// The length of a line is that of `ShapeDocValues.TreeNode` in Lucene
    /// 10.6.1. The bits are those of the private Java field; the `hypot` of the
    /// platform gives other ones for every line here.
    #[test]
    fn line_lengths_equal_lucene() {
        for ([a_x, a_y, b_x, b_y], bits) in [
            (
                [289_763_000, 223_906_000, -1_786_254_000, -338_350_000],
                0x4065_f322_8023_c0ec_u64,
            ),
            (
                [440_597_000, 1_674_214_000, -213_029_000, 1_041_594_000],
                0x404e_6ea2_7101_bbee,
            ),
            (
                [-1_463_367_000, 1_654_619_000, -1_661_243_000, 1_644_828_000],
                0x4030_9741_ef8e_57e7,
            ),
            (
                [-1_483_597_000, -1_571_327_000, -399_070_000, 1_292_204_000],
                0x4062_d1a5_a5e6_4bc9,
            ),
            (
                [273_809_000, -1_406_152_000, -1_050_434_000, 2_076_007_000],
                0x4066_eb38_f84b_bdcb,
            ),
            (
                [-257_331_000, 1_859_853_000, -995_432_000, -1_009_941_000],
                0x4060_e806_eba9_02a1,
            ),
        ] {
            let mut t = DecodedTriangle {
                triangle_type: TriangleType::Line,
                ..DecodedTriangle::default()
            };
            t.set_values(a_x, a_y, true, b_x, b_y, true, a_x, a_y, true);
            let node = TreeNode::new(t, ShapeCoordinateSystem::Geographic).unwrap();
            assert_eq!(node.length.to_bits(), bits, "{t:?}");
        }
    }

    /// A value that ends inside its header fails as `ByteArrayDataInput`'s
    /// `bytes[pos++]` does, with an `ArrayIndexOutOfBoundsException` that
    /// escapes the constructor's `catch (IOException e)` unwrapped
    /// (`ShapeDocValues.java:83-92, 686-689`). Measured against
    /// `lucene-core-10.5.0.jar` (`oracle/fix/LastPass.java`, case B, the same
    /// with and without `-ea`): `LatLonShape.createLatLonShapeDocValues(new
    /// BytesRef(new byte[] {0, 1}))` throws
    /// `java.lang.ArrayIndexOutOfBoundsException: Index 2 out of bounds for
    /// length 2`, with no cause.
    #[test]
    fn a_truncated_shape_doc_value_escapes_unwrapped_as_in_lucene() {
        let data = BytesRef::new(vec![VERSION, 1]);
        match ShapeDocValues::from_binary_value(data, ShapeCoordinateSystem::Geographic) {
            Err(ref __lerr)
                if let LuceneErrorKind::Unchecked {
                    class: "java.lang.ArrayIndexOutOfBoundsException",
                    message: Some(message),
                    cause: None,
                } = &__lerr.kind =>
            {
                assert_eq!(message, "Index 2 out of bounds for length 2");
            }
            other => panic!("expected the unwrapped index failure, got {other:?}"),
        }
    }

    /// `assert this.version == VERSION` (`ShapeDocValues.java:689`): a debug
    /// build — Java under `-ea` — stops on another version byte.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "assertion `left == right` failed")]
    fn another_version_byte_trips_lucenes_assertion_in_debug_builds() {
        let _ = ShapeDocValues::from_binary_value(
            BytesRef::new(vec![VERSION + 1, 0]),
            ShapeCoordinateSystem::Geographic,
        );
    }

    /// Lucene 10.6.1's `ShapeDocValues.newGeometryQuery` is `return null;`
    /// for every field and relation (`ShapeDocValues.java:156-161`).
    #[test]
    fn new_geometry_query_returns_none_for_every_relation() {
        for relation in [
            QueryRelation::Intersects,
            QueryRelation::Within,
            QueryRelation::Disjoint,
            QueryRelation::Contains,
        ] {
            assert!(ShapeDocValues::new_geometry_query("shape", relation).is_none());
        }
    }

    /// A bounding-box coordinate past the `int` range: `readBBox` narrows
    /// `data.readVLong() + Integer.MIN_VALUE` with `Math.toIntExact`
    /// (`ShapeDocValues.java:601-605`), which throws
    /// `ArithmeticException("integer overflow")`.
    #[test]
    fn a_coordinate_past_an_int_is_an_integer_overflow() {
        let mut output = crate::store::ByteBuffersDataOutput::new();
        output.write_byte(VERSION).unwrap();
        output.write_v_int(1).unwrap();
        // `minX`: 2^33 + Integer.MIN_VALUE is past Integer.MAX_VALUE.
        output.write_v_long(1i64 << 33).unwrap();
        let data = BytesRef::new(output.to_array_copy().unwrap());
        let error = match ShapeDocValues::from_binary_value(data, ShapeCoordinateSystem::Cartesian)
        {
            Ok(_) => panic!("the coordinate does not fit an int"),
            Err(error) => error,
        };
        assert!(
            matches!(&error.kind, LuceneErrorKind::Arithmetic(m) if m == "integer overflow"),
            "{error:?}"
        );
    }
}

#[cfg(test)]
mod reader_clone_tests {
    use super::*;

    /// #594: `Reader.clone()` is `new Reader(ShapeDocValues.this.data)`: a
    /// reader over the same bytes that reads from offset 0, whatever the
    /// position of the reader it was cloned from.
    #[test]
    fn reader_clone_reads_from_the_start() {
        let bytes = [7u8, 8, 9];
        let mut reader = SliceDataInput::new(&bytes);
        assert_eq!(reader.read_byte().unwrap(), 7);
        assert_eq!(reader.read_byte().unwrap(), 8);
        let mut clone = reader.clone_reader();
        assert_eq!(clone.position(), 0);
        assert_eq!(clone.read_byte().unwrap(), 7);
        assert_eq!(reader.position(), 2, "the original keeps its position");
        assert_eq!(reader.read_byte().unwrap(), 9);
    }
}
