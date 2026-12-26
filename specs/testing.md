# Rucene — Testing and Quality Specification

**Spec ID:** TEST  
**Scope:** Unit tests, integration tests, portability tests, fuzzing, benchmarks, and CI/quality gates.

## 1. Test pyramid

Every module ships with:

1. **Unit tests** in the same file (`#[cfg(test)] mod tests`) for individual structs and functions.
2. **Integration tests** under `tests/` that exercise end-to-end workflows (index, search, commit).
3. **Portability tests** that compare Rucene output with reference Java Lucene 10.6.1 index trees.
4. **Property-based / fuzzing tests** for parsers and data structures that consume untrusted bytes.

## 2. Portability tests

Portability tests are first-class citizens. They must:

- Use reference indexes produced by pre-compiled Java Lucene 10.6.1 artefacts.
- Compare complete directory trees byte-by-byte.
- Cover round-trips: Java → Rucene → Java and Rucene → Java → Rucene.
- Include edge cases (empty index, single segment, multiple segments, deleted docs, merges).

## 3. Benchmarks

- **Harness:** `crates/rucene-benchmark` ports Lucene's `lucene/benchmark` (`byTask`), and `tools/bench-compare` runs the same `.alg` with Lucene 10.6.1 (JDK 25) and Rucene on the same data, and prints both reports side by side (rmp #673, #677). The repository has no `benches/` directory and no `[[bench]]` target; `criterion` is declared as a dev-dependency of `rucene` but no target uses it.
- The comparison measures elapsed time per `byTask` operation and per algorithm; it does not yet measure query latency percentiles or memory usage.
- The target is to be **equal or better** than Java Lucene 10.6.1 across all dimensions.
- No benchmark ran for release 0.1.0. Releases 0.2.0 and 0.3.0 report their comparisons with Lucene 10.5.0 (`docs/releases/0.2.0.md`, `docs/releases/0.3.0.md`). Release 0.4.0 reports its comparison with Lucene 10.6.1 (`docs/releases/0.4.0.md`).
- The comparison with Lucene 10.6.1 covers the 28 `conf` algorithms with a comparable total, on two hosts. The per-algorithm tables are in the logs of rmp #784 and #786; the totals are in `README.md`.
- **Configuration of a valid comparison:** Rucene built inside the repository, so that `.cargo/config.toml` sets its flags (`target-cpu=x86-64-v3` and jumps kept within 32-byte boundaries), against Java with the options of `run.sh`: `-Xmx1g` and no `jdk.incubator.vector`. A harness built outside the repository needs `RUSTFLAGS="-C target-cpu=x86-64-v3 -C llvm-args=-x86-branches-within-32B-boundaries"`.

## 4. Fuzzing

- `proptest` is used from the first sprint for structures such as `BytesRef`, bit sets, packed ints, and numeric encoders.
- Dedicated fuzz targets are added for every parser that reads external index bytes.
- Every crash is converted into a regression test before the bug is considered fixed.

## 5. Quality gates

Before any task is closed:

- `cargo test` passes.
- `cargo fmt` produces no changes.
- `cargo clippy` passes with no warnings.
- Unit and integration tests cover new code.
- Portability tests are added or updated when index-file behavior changes.
- `rustdoc` is written for every public item.
- A mandatory human review confirms acceptance criteria.

## 6. CI strategy

CI is **local first**. The project uses `just` or shell scripts to run the quality gates locally. A GitHub Actions workflow may be added later when the test suite stabilizes.

## 7. Fixture management

- Fixture generation scripts are under `tests/fixtures/`.
- Generated reference indexes are stored in a versioned location (e.g., LFS or pinned release artefacts).
- Fixture README documents how to regenerate them for a new Lucene version.
