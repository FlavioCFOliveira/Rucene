//! `java.lang.Math` functions with the results of the JDK 25 HotSpot JVM.
//!
//! | Rucene | JDK |
//! | --- | --- |
//! | [`sin`], [`cos`], [`tan`], [`asin`], [`acos`], [`atan`], [`atan2`], [`pow`], [`sqrt`], [`ieee_remainder`], [`exp`], [`tanh`], [`log()`], [`log1p`], [`hypot`], [`min_f32`], [`min_f64`], [`max_f32`], [`max_f64`] | `java.lang.Math` |
//!
//! `java.lang.Math` may use any algorithm within 1 ulp; each function here is
//! the matching [`StrictMath`] (fdlibm) function. Measured on JDK 25.0.5
//! (x86_64), over the edge cases and 1,000,000 seeded inputs each
//! (`tests/java_math_oracle.rs`, rmp #628):
//!
//! * `Math.asin`, `acos`, `atan`, `atan2`, `sqrt`, `IEEEremainder`, `log1p`
//!   and `hypot` equal `StrictMath` bit for bit on HotSpot's default settings,
//!   in the interpreter, C1 and C2.
//! * **Divergence.** `Math.sin`, `cos`, `tan` and `pow` on default x86_64
//!   HotSpot use its LIBM intrinsics (`UseLibmIntrinsic`), whose results
//!   differ from `StrictMath` by 1 ulp on about 3 % of inputs (2.6 % to
//!   3.9 %). The port uses fdlibm for them (user decision, rmp #628): it
//!   equals `java.lang.Math` under `-XX:-UseLibmIntrinsic` and on JVMs
//!   without those intrinsics, and is the same on every platform. The Java
//!   oracles of the tests run with `-XX:-UseLibmIntrinsic`.
//! * `Math.exp` and `Math.tanh` (icu4j's LSTM break engine, rmp #647) and
//!   `Math.log` (`LogMergePolicy`) follow
//!   the same decision: fdlibm `StrictMath`, equal to `java.lang.Math` under
//!   `-XX:-UseLibmIntrinsic`.
//!
//! # Which functions a caller uses
//!
//! * **A Java line that calls `StrictMath`** uses fdlibm, whose results Java
//!   specifies bit for bit: [`StrictMath`] for the tables of `SloppyMath`, and
//!   the `strict_math` of `randomizedtesting` for `java.util.Random`.
//! * **A Java line that calls `Math`** uses this module in the callers settled by
//!   rmp #628, whose oracles compare with Java under `-XX:-UseLibmIntrinsic`:
//!   the geometry crates (`rucene-spatial3d`, `rucene-spatial-extras`,
//!   `s2-geometry`, `spatial4j`), `TieredMergePolicy`, `LogMergePolicy`,
//!   `InitializedHnswGraphBuilder`, the powers of `StableTflSimilarity` and the
//!   LSTM break engine of `icu4j`.
//! * **`Math.acos`, `Math.hypot` and `Math.log1p`** use [`acos`], [`hypot`] and
//!   [`log1p`] everywhere: HotSpot has no intrinsic for them, `Math` returns the
//!   result of `StrictMath`, and the C library of the platform rounds
//!   differently (of 20,000 inputs, `f64::acos` differs for 1460, `f64::hypot`
//!   for 2485 and `f64::ln_1p` for 11). The callers in the core are
//!   `Rectangle::axis_lat`, the tessellator, `ShapeDocValues` and `softplus`
//!   (user decision, rmp #890).
//! * **Every other Java line that calls `Math`** uses the methods of `f64`,
//!   which call the C library of the platform: the other similarities,
//!   `FeatureField`, the log-odds queries, `PointValues`, `MathUtil`,
//!   `SloppyMath::cos` of large angles and the core geometry (user decision,
//!   rmp #890). For `log`, `exp`, `pow` and `cos` they agree more often than
//!   fdlibm with the intrinsics of a default x86_64 HotSpot (JDK 25.0.5 and
//!   glibc, 20,000 inputs each: `ln` differs for 2 and fdlibm for 729, `powf`
//!   for 26 and fdlibm for 1905), and `log`, `exp` and `pow` are faster. Their
//!   last bit is not specified and can differ between platforms.
//!
//! `Math.pow` is never `f64::powi`, which multiplies repeatedly, unless both are
//! exact.

use super::strict_math::StrictMath;

/// `Math.sin(double)`: [`StrictMath::sin`] (see the module's divergence).
#[inline]
pub fn sin(x: f64) -> f64 {
    StrictMath::sin(x)
}

/// `Math.cos(double)`: [`StrictMath::cos`] (see the module's divergence).
#[inline]
pub fn cos(x: f64) -> f64 {
    StrictMath::cos(x)
}

/// `Math.tan(double)`: [`StrictMath::tan`] (see the module's divergence).
#[inline]
pub fn tan(x: f64) -> f64 {
    StrictMath::tan(x)
}

/// `Math.pow(double, double)`: [`StrictMath::pow`] (see the module's
/// divergence).
#[inline]
pub fn pow(x: f64, y: f64) -> f64 {
    StrictMath::pow(x, y)
}

/// `Math.asin(double)`: [`StrictMath::asin`].
#[inline]
pub fn asin(x: f64) -> f64 {
    StrictMath::asin(x)
}

/// `Math.acos(double)`: [`StrictMath::acos`].
#[inline]
pub fn acos(x: f64) -> f64 {
    StrictMath::acos(x)
}

/// `Math.atan(double)`: [`StrictMath::atan`].
#[inline]
pub fn atan(x: f64) -> f64 {
    StrictMath::atan(x)
}

/// `Math.atan2(double y, double x)`: [`StrictMath::atan2`].
#[inline]
pub fn atan2(y: f64, x: f64) -> f64 {
    StrictMath::atan2(y, x)
}

/// `Math.sqrt(double)`: the correctly rounded square root, which
/// [`f64::sqrt`] and [`StrictMath::sqrt`] both compute.
#[inline]
pub fn sqrt(x: f64) -> f64 {
    x.sqrt()
}

/// `Math.IEEEremainder(double, double)`: [`StrictMath::ieee_remainder`].
#[inline]
pub fn ieee_remainder(x: f64, p: f64) -> f64 {
    StrictMath::ieee_remainder(x, p)
}

/// `Math.exp(double)`: [`StrictMath::exp`] (see the module's divergence).
#[inline]
pub fn exp(x: f64) -> f64 {
    StrictMath::exp(x)
}

/// `Math.log(double)`: [`StrictMath::log`] (see the module's divergence).
#[inline]
pub fn log(x: f64) -> f64 {
    StrictMath::log(x)
}

/// `Math.log1p(double)`: [`StrictMath::log1p`].
#[inline]
pub fn log1p(x: f64) -> f64 {
    StrictMath::log1p(x)
}

/// `Math.hypot(double, double)`: [`StrictMath::hypot`].
#[inline]
pub fn hypot(x: f64, y: f64) -> f64 {
    StrictMath::hypot(x, y)
}

/// `Math.tanh(double)`: [`StrictMath::tanh`] (see the module's divergence).
#[inline]
pub fn tanh(x: f64) -> f64 {
    StrictMath::tanh(x)
}

/// `Math.min(float, float)`: NaN if either value is NaN, and `-0.0` is
/// smaller than `0.0`.
///
/// [`f32::min`] drops the NaN, and may return either zero.
#[inline]
pub fn min_f32(a: f32, b: f32) -> f32 {
    if a == 0.0 && b == 0.0 && b.is_sign_negative() {
        b
    } else if a.is_nan() || a <= b {
        a
    } else {
        b
    }
}

/// `Math.max(float, float)`: NaN if either value is NaN, and `0.0` is
/// larger than `-0.0`; see [`min_f32`].
#[inline]
pub fn max_f32(a: f32, b: f32) -> f32 {
    if a == 0.0 && b == 0.0 && a.is_sign_negative() {
        b
    } else if a.is_nan() || a >= b {
        a
    } else {
        b
    }
}

/// `Math.min(double, double)`: NaN if either value is NaN, and `-0.0` is
/// smaller than `0.0`.
///
/// [`f64::min`] drops the NaN, and may return either zero.
#[inline]
pub fn min_f64(a: f64, b: f64) -> f64 {
    if a == 0.0 && b == 0.0 && b.is_sign_negative() {
        b
    } else if a.is_nan() || a <= b {
        a
    } else {
        b
    }
}

/// `Math.max(double, double)`: NaN if either value is NaN, and `0.0` is
/// larger than `-0.0`; see [`min_f64`].
#[inline]
pub fn max_f64(a: f64, b: f64) -> f64 {
    if a == 0.0 && b == 0.0 && a.is_sign_negative() {
        b
    } else if a.is_nan() || a >= b {
        a
    } else {
        b
    }
}
