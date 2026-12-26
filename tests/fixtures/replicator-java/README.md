# Java test sources of `lucene/replicator`

The 11 files of `org/apache/lucene/replicator/nrt/` are **unchanged copies** of
`lucene/replicator/src/test/org/apache/lucene/replicator/nrt/` in Apache Lucene
at tag `releases/lucene/10.6.1` (<https://github.com/apache/lucene>), licence
headers included. They are licensed under the Apache License, Version 2.0
(`licenses/Apache-2.0.txt`); see `NOTICE`. Do not edit them.

They let the tests of `rucene-replicator` start a Java node, `TestSimpleServer`,
that replicates with a Rucene node (rmp #799).

* **Compile the 11 files together** into one directory, and put that directory
  and the jars on one class path: the files use package-private members of the
  module. `TestSimpleServer` needs `TestStressNRTReplication`, and through it
  the others.
* The jars are those of `Module::Replicator` in `tests/sprint17_oracle/mod.rs`:
  `lucene-core`, `lucene-replicator`, `lucene-analysis-common`,
  `lucene-test-framework` and `lucene-codecs` 10.6.1,
  `randomizedtesting-runner` 2.9.2, `junit` 4.13.1 and `hamcrest` 2.2.
* `java -m jdk.compiler/com.sun.tools.javac.Main` is the compiler where no
  `javac` command is installed.

Check them against a clone of the tag; only this file may differ:

```bash
diff -r <lucene>/lucene/replicator/src/test tests/fixtures/replicator-java
```
