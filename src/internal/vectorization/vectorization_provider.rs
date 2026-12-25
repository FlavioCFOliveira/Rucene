//! Port of `org.apache.lucene.internal.vectorization.VectorizationProvider`.

#![deny(unsafe_code)]

use std::fmt::Debug;
use std::panic::Location;
use std::sync::{Arc, LazyLock};

use crate::codecs::hnsw::FlatVectorsScorer;
use crate::error::{LuceneError, Result};
use crate::internal::vectorization::{
    DefaultDocValuesRangeSupport, DefaultVectorizationProvider, DocValuesBulkDecodeSupport,
    DocValuesRangeSupport, PostingDecodingUtil, VectorUtilSupport,
};
use crate::store::IndexInput;
use crate::util::jvm::HotspotVMOptions;
use crate::util::Constants;

/// A provider of vectorization implementations.
///
/// Equivalent to `org.apache.lucene.internal.vectorization.VectorizationProvider`.
///
/// Lucene picks an implementation at run time: an optimized one built on the
/// `jdk.incubator.vector` (Panama) API when the JVM makes it available, and the
/// scalar [`DefaultVectorizationProvider`] otherwise. Use [`get_instance`] to
/// obtain the singleton for the current runtime; see the [module docs](super)
/// for which implementations exist in this port.
///
/// # Divergences from Lucene 10.5.0
///
/// * **Trait, not an abstract class.** Java hides the constructor so that only
///   classes in the same package can extend `VectorizationProvider`; Rust has
///   no package visibility, so any crate could implement this trait. The
///   restriction is documentary here.
/// * **Free functions for the statics.** Java exposes
///   `VectorizationProvider.getInstance()` and the package-private
///   `lookup(boolean)` as static methods on the class. A `dyn`-compatible Rust
///   trait cannot carry them, so they are the module-level [`get_instance`] and
///   [`lookup`] functions.
/// * **`Send + Sync + Debug` bounds.** Not in the Java class; Rust needs them
///   because the singleton lives in a `static`.
pub trait VectorizationProvider: Send + Sync + Debug {
    /// Returns a singleton (stateless) [`VectorUtilSupport`] to support SIMD
    /// usage in [`crate::util::vector_util`].
    ///
    /// Equivalent to `VectorizationProvider.getVectorUtilSupport()`.
    fn get_vector_util_support(&self) -> &dyn VectorUtilSupport;

    /// Returns a [`FlatVectorsScorer`] that supports the Lucene99 format.
    ///
    /// Equivalent to `VectorizationProvider.getLucene99FlatVectorsScorer()`.
    fn get_lucene99_flat_vectors_scorer(&self) -> Arc<dyn FlatVectorsScorer>;

    /// Returns a [`FlatVectorsScorer`] that supports the Lucene99 scalar
    /// quantized format.
    ///
    /// Equivalent to
    /// `VectorizationProvider.getLucene99ScalarQuantizedVectorsScorer()`.
    fn get_lucene99_scalar_quantized_vectors_scorer(&self) -> Arc<dyn FlatVectorsScorer>;

    /// Creates a new [`PostingDecodingUtil`] for the given input.
    ///
    /// Equivalent to `VectorizationProvider.newPostingDecodingUtil(IndexInput)`.
    ///
    /// # Errors
    ///
    /// Returns any error raised while inspecting the input. Lucene declares
    /// `throws IOException` for the same reason: a provider may need to map the
    /// input before it can decide which decoder to hand back.
    fn new_posting_decoding_util(&self, input: Box<dyn IndexInput>) -> Result<PostingDecodingUtil>;

    /// Returns a [`DocValuesRangeSupport`] for SIMD-accelerated range
    /// evaluation.
    ///
    /// Equivalent to `VectorizationProvider.getDocValuesRangeSupport()`,
    /// including the default implementation that returns the scalar singleton.
    fn get_doc_values_range_support(&self) -> &'static dyn DocValuesRangeSupport {
        static DEFAULT: DefaultDocValuesRangeSupport = DefaultDocValuesRangeSupport::INSTANCE;
        &DEFAULT
    }

    /// Returns a [`DocValuesBulkDecodeSupport`] instance for bulk numeric value
    /// decode.
    ///
    /// Equivalent to `VectorizationProvider.getDocValuesBulkDecodeSupport()`.
    fn get_doc_values_bulk_decode_support(&self) -> &'static dyn DocValuesBulkDecodeSupport;
}

#[cfg(test)]
thread_local! {
    /// Test instrumentation: how many decoders the providers built on this
    /// thread through [`VectorizationProvider::new_posting_decoding_util`].
    pub(crate) static NEW_POSTING_DECODING_UTIL_CALLS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Test instrumentation: counts one provider-built decoder.
#[inline]
pub(crate) fn note_new_posting_decoding_util() {
    #[cfg(test)]
    NEW_POSTING_DECODING_UTIL_CALLS.with(|calls| calls.set(calls.get() + 1));
}

/// The classes Lucene allows to call `VectorizationProvider.getInstance()`.
///
/// Equivalent to the private `VectorizationProvider.VALID_CALLERS` set. Lucene
/// enforces it in `ensureCaller()` with a `StackWalker`, throwing
/// `IllegalCallerException` for anybody else.
///
/// # Divergence from Lucene 10.5.0
///
/// Rust has no stack walker that can report the *caller's* type, so the list
/// itself is documentation; [`ensure_caller`] enforces the rule against the
/// parallel list of Rucene source files, [`VALID_CALLER_FILES`].
pub const VALID_CALLERS: &[&str] = &[
    "org.apache.lucene.codecs.hnsw.FlatVectorScorerUtil",
    "org.apache.lucene.util.VectorUtil",
    "org.apache.lucene.codecs.lucene104.Lucene104PostingsReader",
    "org.apache.lucene.codecs.lucene104.PostingIndexInput",
    "org.apache.lucene.codecs.lucene90.Lucene90DocValuesProducer",
    "org.apache.lucene.tests.util.TestSysoutsLimits",
];

/// The Rucene source files whose call sites stand in for [`VALID_CALLERS`].
///
/// Equivalent to the same set, expressed the way [`ensure_caller`] can check
/// it. Java compares the calling class's fully qualified name; Rust exposes no
/// runtime type for a stack frame, so the port compares the caller's *source
/// file*, which `#[track_caller]` does report. Each entry is the Rucene file
/// holding the port of the Lucene class on the same line of [`VALID_CALLERS`].
///
/// `org.apache.lucene.tests.util.TestSysoutsLimits`, the last of Lucene's valid
/// callers, is a class of the test framework with no counterpart in this crate;
/// `TEST_DIR` stands in for it, exactly as
/// [`TestSecrets`](crate::internal::tests_hooks::TestSecrets) substitutes a
/// directory for Lucene's test-framework package.
pub const VALID_CALLER_FILES: &[&str] = &[
    "src/codecs/hnsw/flat_vectors.rs",
    "src/util/vector_util.rs",
    "src/codecs/lucene104/postings_reader.rs",
    "src/codecs/lucene104/posting_index_input.rs",
    "src/codecs/lucene90/doc_values.rs",
];

/// The directory that stands in for Lucene's test framework in
/// [`VALID_CALLER_FILES`].
const TEST_DIR: &str = "tests/";

/// The system property that raises the Java feature version this class will
/// provide optimized implementations for.
///
/// Equivalent to the private
/// `VectorizationProvider.UPPER_JAVA_FEATURE_VERSION_SYSPROP`.
pub const UPPER_JAVA_FEATURE_VERSION_SYSPROP: &str =
    "org.apache.lucene.vectorization.upperJavaFeatureVersion";

/// The highest Java feature version Lucene 10.6.1 ships support for.
///
/// Equivalent to the private
/// `VectorizationProvider.DEFAULT_UPPER_JAVA_FEATURE_VERSION`.
pub const DEFAULT_UPPER_JAVA_FEATURE_VERSION: i32 = 27;

/// The warning Lucene logs when the runtime is not a HotSpot VM.
const NOT_HOTSPOT_VM_WARNING: &str =
    "Java runtime is not using Hotspot VM; Java vector incubator API can't be enabled.";

/// The warning Lucene logs when the vector incubator module is not readable.
const VECTOR_MODULE_NOT_READABLE_WARNING: &str = "Java vector incubator module is not readable. For optimal vector performance, pass '--add-modules jdk.incubator.vector' to enable Vector API.";

/// Reads the Java feature version up to which optimized implementations are
/// offered.
///
/// Equivalent to the private static
/// `org.apache.lucene.internal.vectorization.VectorizationProvider#getUpperJavaFeatureVersion`,
/// which backs the `UPPER_JAVA_FEATURE_VERSION` field. Java reads the property
/// with `System.getProperty` and raises the default with `Math.max`, keeping
/// the default and logging a warning when the value cannot be read or parsed;
/// this port reads the process environment, which is where this crate resolves
/// every system property, and reproduces the same three outcomes.
pub fn get_upper_java_feature_version() -> i32 {
    let mut runtime_version = DEFAULT_UPPER_JAVA_FEATURE_VERSION;
    match std::env::var(UPPER_JAVA_FEATURE_VERSION_SYSPROP) {
        Ok(value) => match value.parse::<i32>() {
            Ok(parsed) => runtime_version = parsed.max(runtime_version),
            Err(_) => log::warn!(
                "Cannot read sysprop {UPPER_JAVA_FEATURE_VERSION_SYSPROP}, so the default value will be used."
            ),
        },
        Err(std::env::VarError::NotPresent) => {}
        Err(_) => log::warn!(
            "Cannot read sysprop {UPPER_JAVA_FEATURE_VERSION_SYSPROP}, so the default value will be used."
        ),
    }
    runtime_version
}

/// The setting that stands in for the JVM option `--add-modules
/// jdk.incubator.vector`: `rucene.vectorization.addVectorModule`.
///
/// **Divergence from Lucene 10.5.0, declared.** Java enables its Panama
/// vectorization provider when the JVM is HotSpot and the
/// `jdk.incubator.vector` module was added to the boot layer at launch; a Java
/// launch without the module runs the scalar provider. A Rust binary has
/// neither a HotSpot VM nor a module layer, so both of those gates would refuse
/// for ever and the ported Panama kernels could never be selected. This
/// setting is the port's form of adding the module: it is read, like every
/// system property of this crate, through `Constants.getSysProp` (the process
/// environment), and when its value is `true` (ignoring case, as
/// `Boolean.parseBoolean`) [`lookup`] treats the HotSpot gate and the
/// vector-module gate as passing. Every other gate — JVMCI, the client VM, the
/// 128-bit minimum vector size and the provider's constructor — still runs as
/// in Java. Unset, or any other value, keeps Java's behaviour without the
/// module: the scalar provider. The name is not a Java system property.
pub const ADD_VECTOR_MODULE_SYSPROP: &str = "rucene.vectorization.addVectorModule";

/// Whether [`ADD_VECTOR_MODULE_SYSPROP`] is `true`.
pub fn vector_module_added() -> bool {
    Constants::get_sys_prop(ADD_VECTOR_MODULE_SYSPROP)
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

/// Looks up the incubating vector module, returning its name when the runtime
/// makes it readable.
///
/// Equivalent to the private static
/// `org.apache.lucene.internal.vectorization.VectorizationProvider#lookupVectorModule`,
/// which asks Lucene's own `ModuleLayer` — or the boot layer, when Lucene is
/// unnamed — for `jdk.incubator.vector`, so that [`lookup`] can refuse the
/// Panama provider when the JVM was launched without it.
///
/// # Divergence from Lucene 10.5.0
///
/// A Rust binary has no module layer. The module counts as present exactly
/// when [`ADD_VECTOR_MODULE_SYSPROP`] is set to `true`, the port's form of
/// `--add-modules jdk.incubator.vector` (see there).
pub fn lookup_vector_module() -> Option<&'static str> {
    vector_module_added().then_some("jdk.incubator.vector")
}

/// Normalises the path [`Location::caller`] reports so that a host which spells
/// it with backslashes compares equal to the forward-slash paths recorded in
/// [`VALID_CALLER_FILES`].
fn caller_file(location: &Location<'static>) -> String {
    location.file().replace('\\', "/")
}

/// This file's path relative to the rucene crate root, forward-slashed.
const THIS_FILE_IN_CRATE: &str = "src/internal/vectorization/vectorization_provider.rs";

/// The prefix the compiler puts before every rucene source path.
///
/// [`Location::caller`] and [`file!`] report paths in the same form: relative
/// to the workspace root when rucene is a workspace member (`""` here, since
/// rucene is the root), and absolute when rucene is built as a path or
/// registry dependency of another workspace (`/…/rucene/`). Either way, the
/// prefix is what [`file!`] reports for this file minus
/// [`THIS_FILE_IN_CRATE`], so a caller is one of rucene's own files exactly
/// when its path is this prefix followed by one of [`VALID_CALLER_FILES`].
static CRATE_ROOT_PREFIX: LazyLock<String> = LazyLock::new(|| {
    let this_file = file!().replace('\\', "/");
    match this_file.strip_suffix(THIS_FILE_IN_CRATE) {
        Some(prefix) => prefix.to_owned(),
        // Unreachable while this file stays at `THIS_FILE_IN_CRATE` (a unit
        // test pins it); with no prefix every rucene path then mismatches and
        // the check refuses, which errs on Java's side.
        None => this_file,
    }
});

/// Decides whether `file`, a caller path normalised by [`caller_file`], is the
/// port of one of Lucene's valid callers, given the compiler's rucene path
/// prefix `crate_root_prefix` (see [`CRATE_ROOT_PREFIX`]).
///
/// The match is exact on the whole path: a file elsewhere whose path merely
/// ends like one of [`VALID_CALLER_FILES`] is refused, as Java refuses a class
/// of the same simple name in another package.
fn is_valid_caller_file(file: &str, crate_root_prefix: &str) -> bool {
    file.strip_prefix(crate_root_prefix)
        .is_some_and(|in_crate| {
            VALID_CALLER_FILES.contains(&in_crate) || in_crate.starts_with(TEST_DIR)
        })
}

/// Checks that the singleton getter was called from a known Lucene class.
///
/// Equivalent to the private static
/// `org.apache.lucene.internal.vectorization.VectorizationProvider#ensureCaller`.
/// Java runs a `StackWalker` over `s.skip(2).limit(1)` — that is, the caller of
/// `getInstance()` — and matches its class name against [`VALID_CALLERS`]. Rust
/// exposes no runtime type for a stack frame, so this port uses the one caller
/// identity stable Rust does provide: `#[track_caller]` on both this function
/// and [`get_instance`] makes [`Location::caller`] resolve to the call site of
/// `get_instance`, the very frame Java's `skip(2).limit(1)` selects, and the
/// comparison is then made against [`VALID_CALLER_FILES`] rather than against
/// class names. The caller's path must be rucene's own source path, whichever
/// form the compiler gives it (workspace-relative or absolute, see
/// [`CRATE_ROOT_PREFIX`]), so the check also holds when rucene is a dependency
/// of another workspace.
///
/// # Errors
///
/// Returns Java's `IllegalCallerException` with Lucene's message
/// (`VectorizationProvider.java`, `ensureCaller`), when the caller is not one
/// of the known Lucene classes.
#[track_caller]
pub fn ensure_caller() -> Result<()> {
    let file = caller_file(Location::caller());
    if !is_valid_caller_file(&file, &CRATE_ROOT_PREFIX) {
        return Err(LuceneError::from(crate::error::LuceneErrorKind::Unchecked {
            class: "java.lang.IllegalCallerException",
            message: Some(
                "VectorizationProvider is internal and can only be used by known Lucene classes."
                    .to_string(),
            ),
            cause: None,
        }));
    }
    Ok(())
}

/// Holds the singleton, initialized on first use.
///
/// Equivalent to the private `VectorizationProvider.Holder` class, which exists
/// in Java to prevent a classloading deadlock. [`LazyLock`] gives the same
/// initialize-once-on-first-access behaviour.
static HOLDER: LazyLock<Arc<dyn VectorizationProvider>> = LazyLock::new(|| lookup(false));

/// Returns the default instance of the provider matching the vectorization
/// possibilities of the actual runtime.
///
/// Equivalent to `VectorizationProvider.getInstance()`.
///
/// # Panics
///
/// Panics when the caller is not one of the known Lucene classes, which is
/// what [`ensure_caller`] decides. Java throws `IllegalCallerException`, an
/// unchecked exception, from a method whose declared result is the provider
/// itself; a panic is that contract's Rust counterpart, since returning
/// [`Result`] here would change the signature Lucene specifies.
#[track_caller]
pub fn get_instance() -> Arc<dyn VectorizationProvider> {
    if let Err(error) = ensure_caller() {
        panic!("{error}");
    }
    Arc::clone(&HOLDER)
}

/// Selects the provider that matches the current runtime.
///
/// Equivalent to the package-private `VectorizationProvider.lookup(boolean)`
/// (`VectorizationProvider.java:145-218`), which Lucene exposes for its own
/// tests. The gates run in Java's order, each falling back to
/// [`DefaultVectorizationProvider`] with Java's warning:
///
/// 1. `Constants.IS_HOTSPOT_VM` —
///    [`HotspotVMOptions::is_hotspot_vm`] (declared `false` in a Rust binary),
///    or [`ADD_VECTOR_MODULE_SYSPROP`];
/// 2. `Constants.IS_JVMCI_VM` — [`Constants::is_jvmci_vm`]. Java applies this
///    gate only below Java 25; a Rust binary has neither a JVMCI compiler nor a
///    Java feature version, so the gate is kept without that condition;
/// 3. the readability of `jdk.incubator.vector` — [`lookup_vector_module`];
/// 4. outside `test_mode`, `Constants.IS_CLIENT_VM` —
///    [`Constants::is_client_vm`] (the `tests.vectorsize` /
///    `tests.forceintegervectors` half of this gate is not ported, see
///    [`PanamaVectorConstants`](super::PanamaVectorConstants));
/// 5. the Panama provider's constructor, which refuses a preferred vector
///    size below 128 bits (`PanamaVectorizationProvider.java:75`).
///
/// **Divergence from Lucene 10.6.1, declared.** Java's first gate refuses
/// the Panama provider on any VM that is not HotSpot. A Rust binary is not
/// one, so here the gate also passes when [`ADD_VECTOR_MODULE_SYSPROP`] is
/// `true`, the setting that stands in for adding the vector module (see
/// there for why); without it the gate refuses, as Java's does.
///
/// Lucene's outer check of the Java feature version against
/// `UPPER_JAVA_FEATURE_VERSION` has no counterpart: there is no Java runtime
/// version in a Rust binary. Without the `mmap` feature the crate has no Panama
/// provider, and the last step returns the scalar one.
pub fn lookup(test_mode: bool) -> Arc<dyn VectorizationProvider> {
    if !HotspotVMOptions::is_hotspot_vm() && !vector_module_added() {
        log::warn!("{NOT_HOTSPOT_VM_WARNING}");
        return Arc::new(DefaultVectorizationProvider::new());
    }
    if Constants::is_jvmci_vm() {
        log::warn!(
            "Java runtime is using JVMCI Compiler; Java vector incubator API can't be enabled."
        );
        return Arc::new(DefaultVectorizationProvider::new());
    }
    if lookup_vector_module().is_none() {
        log::warn!("{VECTOR_MODULE_NOT_READABLE_WARNING}");
        return Arc::new(DefaultVectorizationProvider::new());
    }
    if !test_mode && Constants::is_client_vm() {
        log::warn!("C2 compiler is disabled; Java vector incubator API can't be enabled");
        return Arc::new(DefaultVectorizationProvider::new());
    }
    new_panama_provider()
}

/// Constructs the Panama provider, or the scalar one when its constructor
/// refuses (`UnsupportedOperationException` in Java).
#[cfg(feature = "mmap")]
fn new_panama_provider() -> Arc<dyn VectorizationProvider> {
    match super::PanamaVectorizationProvider::new() {
        Ok(provider) => Arc::new(provider),
        Err(error) => {
            let message = match error.kind() {
                crate::error::LuceneErrorKind::UnsupportedOperation { message, .. } => {
                    message.clone()
                }
                _ => error.to_string(),
            };
            log::warn!("Java vector incubator API was not enabled. {message}");
            Arc::new(DefaultVectorizationProvider::new())
        }
    }
}

/// Without the `mmap` feature there is no Panama provider.
#[cfg(not(feature = "mmap"))]
fn new_panama_provider() -> Arc<dyn VectorizationProvider> {
    Arc::new(DefaultVectorizationProvider::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #757: `DEFAULT_UPPER_JAVA_FEATURE_VERSION` of Lucene 10.6.1
    /// (`VectorizationProvider.java`), when the setting is absent.
    #[test]
    fn upper_java_feature_version_defaults_to_27() {
        assert!(std::env::var_os(UPPER_JAVA_FEATURE_VERSION_SYSPROP).is_none());
        assert_eq!(get_upper_java_feature_version(), 27);
    }

    /// `THIS_FILE_IN_CRATE` names this file, so the prefix derivation holds.
    #[test]
    fn this_file_in_crate_is_a_suffix_of_file_macro() {
        let this_file = file!().replace('\\', "/");
        assert!(this_file.ends_with(THIS_FILE_IN_CRATE));
        assert_eq!(
            format!("{}{THIS_FILE_IN_CRATE}", *CRATE_ROOT_PREFIX),
            this_file
        );
    }

    /// Regression for the caller check outside the workspace: Cargo reports
    /// absolute source paths for a path or registry dependency, and the check
    /// compared them with workspace-relative ones, so every search of a crate
    /// depending on rucene panicked with `IllegalCallerException`.
    #[test]
    fn valid_caller_matches_relative_and_absolute_crate_paths() {
        for prefix in [
            "",
            "/home/u/.cargo/registry/src/index.crates.io-0000/rucene-0.1.0/",
            "/data/checkout/Rucene/",
        ] {
            for file in VALID_CALLER_FILES {
                assert!(is_valid_caller_file(&format!("{prefix}{file}"), prefix));
            }
            let test_file = format!("{prefix}tests/portability/x.rs");
            assert!(is_valid_caller_file(&test_file, prefix));
            // Not a valid caller, wherever rucene lives.
            let other = format!("{prefix}src/search/index_searcher.rs");
            assert!(!is_valid_caller_file(&other, prefix));
        }
    }

    /// The check is not weakened to a suffix match: a file of another crate
    /// whose path ends like a valid caller is refused, and so is a relative
    /// path when rucene's paths are absolute (and vice versa).
    #[test]
    fn valid_caller_refuses_foreign_paths_with_the_same_suffix() {
        let prefix = "/data/checkout/Rucene/";
        let foreign = "/home/u/app/src/codecs/lucene104/postings_reader.rs";
        assert!(!is_valid_caller_file(foreign, prefix));
        assert!(!is_valid_caller_file("/home/u/app/tests/t.rs", prefix));
        let relative = "src/codecs/lucene104/postings_reader.rs";
        assert!(!is_valid_caller_file(relative, prefix));
        let absolute = "/data/checkout/Rucene/src/codecs/lucene104/postings_reader.rs";
        assert!(!is_valid_caller_file(absolute, ""));
    }

    /// The live check reads the real call site: this module is not the port
    /// of a valid caller, so it is refused with Lucene's message.
    #[test]
    fn ensure_caller_refuses_a_non_lucene_call_site() {
        let error = ensure_caller().unwrap_err().to_string();
        assert!(
            error.contains(
                "VectorizationProvider is internal and can only be used by known Lucene classes."
            ),
            "{error}"
        );
    }
}
