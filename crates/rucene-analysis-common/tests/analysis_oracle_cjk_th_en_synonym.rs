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

//! Java-oracle portability tests of the packages `analysis.cjk` and
//! `analysis.th` (rmp #467), `analysis.en` (#452) and `analysis.synonym` /
//! `analysis.synonym.word2vec` (#453): every analyzer, tokenizer, filter,
//! char filter and factory of each task, with parameterisations of each
//! factory's documented parameters (all 16 `CJKBigramFilter` script flag
//! combinations with and without `outputUnigrams`; the Solr and WordNet
//! synonym formats with `expand`, `ignoreCase`, `tokenizerFactory` and
//! `analyzer`; the word2vec factory over Lucene's test model), analyses the
//! same corpus on Lucene (10.6.1 for Thai, whose package changed there; 10.5.0
//! for the rest) and Rucene through the harness of #446
//! ([`analysis_oracle`]), and every token attribute is compared. The corpus
//! is the harness's standard one (fixed edge cases and seeded random
//! inputs) plus inputs that reach each task's filters.
//!
//! **Thai.** `ThaiTokenizer` splits Thai runs with a dictionary, which the
//! port reads at run time from the installed JDK (`jdk::break_dictionary`);
//! with a JDK on the machine the Thai specs are asserted equal on every
//! input ([`oracle_467_thai_inputs`], which first asserts that source).
//! Without one the port falls back to the ICU 79.1 word list, whose
//! differences on Thai text #447 measures.

mod analysis_oracle;
mod support;

use std::path::{Path, PathBuf};

use analysis_oracle::jvm_fixture::LUCENE_10_6_1;
use analysis_oracle::{corpus, Arg, Chain, Oracle, Spec};
use randomizedtesting::jdk::random::{JdkRandom, Random};
use rucene::analysis::tokenattributes::CharTermAttribute;
use rucene::analysis::{
    Analyzer, CharArraySet, CharFilter, CharReader, StringCharReader, TokenFilter,
    TokenFilterLogic, TokenStream,
};
use rucene::error::Result;
use rucene::util::attribute::AttributeSource;
use rucene_analysis_common::analysis::cjk::cjk_analyzer::CJKAnalyzer;
use rucene_analysis_common::analysis::core::keyword_tokenizer::new_keyword_tokenizer;
use rucene_analysis_common::analysis::en::english_analyzer::EnglishAnalyzer;
use rucene_analysis_common::analysis::th::thai_analyzer::ThaiAnalyzer;
use rucene_analysis_common::analysis::th::thai_char_filter::ThaiCharFilter;
use rucene_analysis_common::jdk::break_dictionary::{thai_dictionary_source, ThaiDictionarySource};
use rucene_test_framework::analysis::{components, shared, sink};
use support::{own, FnAnalyzer};

/// The seed of the random half of the corpus.
const SEED: i64 = 0x0452_0467;

/// The number of random inputs.
const RANDOM_INPUTS: usize = 200;

/// Inputs that reach the filters of the three tasks beyond the standard
/// corpus.
const TASK_INPUTS: &[&str] = &[
    "一二三四五六七八九十 一 二三四 五六七八九 十",
    "あいうえおabcかきくけこ あいうえおabんcかきくけ こ",
    "多くの学生が試験に落ちた。 𩬅艱鍟䇹愯瀛 一丁丂",
    "한국어 텍스트입니다 カタカナ ひらがな 漢字 ﾊﾟﾅｿﾆｯｸ ｳﾞｨｯﾂ ｶﾀｶﾅ ｱﾞｨｯﾂ ﾞｨｯﾂ ﾟﾅｿﾆｯｸ",
    "Ｔｅｓｔ １２３４ Ｔｅst １２34 ＡＢＣ ｱｲｳ ﾜｦﾝ ｰ ｡｢｣､･",
    "一 روبرت موير 一 رُوبرت موير",
    "books book the steven's steven\u{2019}s steven\u{FF07}s queries phrases corpus stress kings",
    "panels aerodynamics congress serious bricks dogs yourselves yours caresses ponies ties caress cats",
    "relational conditional rational valenci hesitanci digitizer conformabli radicalli differentli",
    "vileli analogousli vietnamization predication operator feudalism decisiveness hopefulness",
    "callousness formaliti sensitiviti sensibiliti triplicate formative formalize electriciti electrical",
    "hopeful goodness revival allowance inference airliner gyroscopic adjustable defensible irritant",
    "replacement adjustment dependent adoption homologou communism activate angulariti homologous",
    "effective bowdlerize probate rate cease controll roll generalizations oscillators traditional",
    "running ran runs runner easily fairly abilities happiness organization organizing organized",
    "Lost in the woods wood forest king baron king's evil meany GB gib gigabyte gigabytes MB TV TVs",
    "i-pod ipod ipoooood foo bar baz this test that testing spider man spiderman usa united states",
    "u s a united states of america national hockey league nhl pixima aaa bbb ccc a b c",
    "it i do to nt the that s he you is we what they said not but and know was did are have",
    "there a be all of want she for just think in can going like go time now one so how get good",
];

/// The corpus: the harness's standard corpus and [`TASK_INPUTS`].
fn task_corpus() -> Vec<Vec<u16>> {
    let mut c = corpus::standard(SEED, RANDOM_INPUTS);
    c.extend(TASK_INPUTS.iter().map(|s| s.encode_utf16().collect()));
    c
}

/// Whether `input` holds a character of the Thai block (U+0E00..U+0E7F).
fn has_thai(input: &[u16]) -> bool {
    input.iter().any(|&u| (0x0E00..=0x0E7F).contains(&u))
}

/// A directory holding the resource files the specs name.
fn config_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rucene-oracle-t3-{}-{}", name, std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the config dir");
    for (resource, bytes) in support::TEST_RESOURCES {
        let file = resource.rsplit('/').next().expect("a file name");
        std::fs::write(dir.join(file), bytes).expect("write a test resource");
    }
    let files: [(&str, &str); 5] = [
        (
            "solr-syns.txt",
            "# Solr format\n\
             the, a\n\
             quick, fast, speedy\n\
             fox => dog cat\n\
             caf\u{e9}, coffee\n\
             e mail, email\n\
             wi fi => wifi\n\
             new york => ny\n\
             lucene, apache lucene, search library\n\
             it, that\n\
             \u{4e2d}\u{6587}, chinese\n\
             king's evil => scrofula\n",
        ),
        (
            "wordnet-syns.txt",
            "s(100000001,1,'woods',n,1,0).\n\
             s(100000001,2,'wood',n,1,0).\n\
             s(100000001,3,'forest',n,1,0).\n\
             s(100000002,1,'quick',n,1,0).\n\
             s(100000002,2,'fast',n,1,0).\n\
             s(100000003,1,'king''s evil',n,1,1).\n\
             s(100000003,2,'king''s meany',n,1,1).\n\
             s(100000004,1,'the',n,1,1).\n\
             s(100000004,2,'a',n,1,1).\n",
        ),
        ("stopwords.txt", "the\na\nis\n\u{4e00}\n"),
        ("protwords.txt", "books\nrunning\nsteven's\n"),
        ("stemdict.txt", "dogs\tcat\nbooks\tlibrary\n"),
    ];
    for (file, content) in files {
        std::fs::write(dir.join(file), content).expect("write a config file");
    }
    dir
}

/// A factories spec over the tokenizer `tokenizer` and `filters`.
fn chain(id: &str, dir: &Path, tokenizer: &str, filters: &[(&str, &[(&str, &str)])]) -> Spec {
    let mut chain = Chain::new().config_dir(dir).tokenizer(tokenizer, &[]);
    for (name, params) in filters {
        chain = chain.filter(name, params);
    }
    Spec::factories(id, chain)
}

/// Runs the oracle and checks that Lucene built every spec.
fn assert_oracle(o: &Oracle) {
    let java = o.java_dump();
    o.assert_covers(&java);
    let mut spec_errors: Vec<String> = Vec::new();
    let mut spec = "";
    for line in java.lines() {
        if let Some(id) = line.strip_prefix("spec ") {
            spec = id;
        } else if line.starts_with("spec-error ") {
            spec_errors.push(format!("{spec}: {line}"));
        }
    }
    assert!(
        spec_errors.is_empty(),
        "Lucene refused a spec: {spec_errors:?}"
    );
    if let Err(report) = analysis_oracle::compare(&java, &o.rust_dump(), o) {
        panic!("{report}");
    }
}

// ---------------------------------------------------------------------------
// #467 cjk and th
// ---------------------------------------------------------------------------

#[test]
fn oracle_467_cjk() {
    let dir = config_dir("cjk");
    let mut o = Oracle::new(task_corpus());
    o.spec(Spec::analyzer(
        "cjk-analyzer",
        "org.apache.lucene.analysis.cjk.CJKAnalyzer",
        || Ok(Box::new(CJKAnalyzer::new()) as Box<dyn Analyzer>),
    ))
    .spec(
        Spec::analyzer(
            "cjk-analyzer-stop",
            "org.apache.lucene.analysis.cjk.CJKAnalyzer",
            || {
                Ok(
                    Box::new(CJKAnalyzer::with_stop_words(CharArraySet::from_iter(
                        ["\u{4e00}\u{4e8c}", "the", "abc"],
                        false,
                    ))) as Box<dyn Analyzer>,
                )
            },
        )
        .arg(Arg::CharSet(vec![
            "\u{4e00}\u{4e8c}".into(),
            "the".into(),
            "abc".into(),
        ])),
    );
    // Every script-flag combination of `CJKBigramFilterFactory`, with and
    // without `outputUnigrams`.
    for flags in 0..16 {
        for unigrams in [false, true] {
            let b = |bit: i32| if flags & bit != 0 { "true" } else { "false" };
            let params: [(&str, &str); 5] = [
                ("han", b(1)),
                ("hiragana", b(2)),
                ("katakana", b(4)),
                ("hangul", b(8)),
                ("outputUnigrams", if unigrams { "true" } else { "false" }),
            ];
            o.spec(chain(
                &format!("cjkbigram-{flags}-{unigrams}"),
                &dir,
                "standard",
                &[("cjkBigram", &params)],
            ));
        }
    }
    o.spec(chain(
        "cjkbigram-default",
        &dir,
        "standard",
        &[("cjkBigram", &[])],
    ))
    // over a tokenizer that sets no CJK types: the filter passes tokens through
    .spec(chain(
        "cjkbigram-whitespace",
        &dir,
        "whitespace",
        &[("cjkBigram", &[])],
    ))
    .spec(chain(
        "cjkwidth-filter",
        &dir,
        "whitespace",
        &[("cjkWidth", &[])],
    ))
    .spec(chain(
        "cjkwidth-filter-standard",
        &dir,
        "standard",
        &[
            ("cjkWidth", &[]),
            ("cjkBigram", &[("outputUnigrams", "true")]),
        ],
    ))
    .spec(Spec::factories(
        "cjkwidth-charfilter",
        Chain::new()
            .config_dir(&dir)
            .char_filter("cjkWidth", &[])
            .tokenizer("whitespace", &[]),
    ))
    .spec(Spec::factories(
        "cjkwidth-charfilter-bigram",
        Chain::new()
            .config_dir(&dir)
            .char_filter("cjkWidth", &[])
            .tokenizer("standard", &[])
            .filter("cjkBigram", &[]),
    ))
    .spec(Spec::custom(
        "cjk-custom",
        Chain::new()
            .config_dir(&dir)
            .char_filter("cjkWidth", &[])
            .tokenizer("standard", &[])
            .filter("lowercase", &[])
            .filter("cjkBigram", &[("hangul", "false")]),
    ));
    assert_oracle(&o);
}

/// The Thai specs (`ThaiAnalyzer` and the `thai` tokenizer factory).
fn thai_specs(o: &mut Oracle, dir: &Path) {
    o.spec(Spec::analyzer(
        "thai-analyzer",
        "org.apache.lucene.analysis.th.ThaiAnalyzer",
        || Ok(Box::new(ThaiAnalyzer::new()) as Box<dyn Analyzer>),
    ))
    .spec(
        Spec::analyzer(
            "thai-analyzer-nostop",
            "org.apache.lucene.analysis.th.ThaiAnalyzer",
            || {
                Ok(
                    Box::new(ThaiAnalyzer::with_stop_words(CharArraySet::from_iter(
                        Vec::<&str>::new(),
                        false,
                    ))) as Box<dyn Analyzer>,
                )
            },
        )
        .arg(Arg::CharSet(vec![])),
    )
    .spec(chain("thai-tokenizer", dir, "thai", &[]))
    .spec(chain(
        "thai-tokenizer-lower",
        dir,
        "thai",
        &[("lowercase", &[]), ("decimalDigit", &[])],
    ))
    // the 10.6.0 filters, each alone and chained (#747)
    .spec(Spec::factories(
        "thai-char-filter",
        Chain::new()
            .config_dir(dir)
            .char_filter("thai", &[])
            .tokenizer("whitespace", &[]),
    ))
    .spec(Spec::factories(
        "thai-char-filter-tokenizer",
        Chain::new()
            .config_dir(dir)
            .char_filter("thai", &[])
            .tokenizer("thai", &[]),
    ))
    // one token per output character: `correctOffset` at every output offset
    .spec(Spec::factories(
        "thai-char-filter-offsets",
        Chain::new()
            .config_dir(dir)
            .char_filter("thai", &[])
            .tokenizer("nGram", &[("minGramSize", "1"), ("maxGramSize", "1")]),
    ))
    .spec(chain(
        "thai-normalization",
        dir,
        "whitespace",
        &[("thaiNormalization", &[])],
    ))
    .spec(chain(
        "thai-repeat",
        dir,
        "whitespace",
        &[("thaiRepeat", &[])],
    ))
    .spec(chain(
        "thai-tokenizer-repeat-normalization",
        dir,
        "thai",
        &[("thaiRepeat", &[]), ("thaiNormalization", &[])],
    ));
}

/// Inputs for each rule of `ThaiCharFilter`, `ThaiNormalizer` and
/// `ThaiRepeatFilter` (#747).
const THAI_RULES: &[&str] = &[
    // the double Sara E, once, twice, and split from its pair
    "เเมว เเเเปลก เ เปลก รักเเมวมาก",
    // the decomposed Sara Am, with a tone mark on each side and after it
    "ท\u{E4D}\u{E32}งาน น\u{E4D}\u{E49}\u{E32} น\u{E49}\u{E4D}\u{E32} น\u{E33}\u{E49} ท\u{E4D} \u{E4D}\u{E32}",
    // tone marks before above and below vowels
    "ก\u{E49}\u{E34} บ\u{E48}\u{E31}น ก\u{E48}\u{E38} ก\u{E48}\u{E49}\u{E34} ก\u{E4C}\u{E34}",
    // repeated and different marks
    "ด\u{E35}\u{E35} แม\u{E49}\u{E49} นาาา ไม\u{E48}\u{E49} ไม\u{E48}\u{E49}\u{E4A}\u{E4B} ก\u{E4C}\u{E4C}",
    // Lakkhangyao after Ru, Lu and others
    "ฤๅ ฦๅ กๅ ๅ ฤๅๅ",
    // zero-width characters, inside, around and alone
    "ภาษา\u{200B}ไทย ภาษา\u{200C}ไทย \u{200D}ไทย\u{FEFF} \u{200B} ด\u{E35}\u{200B}\u{E35} เ\u{200B}เ",
    // dangling marks
    "\u{E49}กา \u{E35} \u{E49}\u{E4D}\u{E32}",
    // one, two and six Maiyamok: attached, separate and at the start
    "เร็วๆ มากๆๆ ดีๆๆๆๆๆๆ",
    "เร็ว ๆ มาก ๆๆ ดี ๆๆๆๆๆๆ",
    "ๆ ครับ",
    "ๆๆ ครับ",
    "ๆๆๆๆๆๆ",
    "ๆ",
    "มาก ๆ ๆ ๆๆ ดี",
    "วิ่งเร็วๆ พูดมากๆ นะ foo\u{E46} FOO\u{E46}\u{E46}",
    // digits and case, which the analyzer folds
    "๑๒๓ ภาษาThaiไทย ก่อน 2560 ๒๕๖๐ๆ",
    "ที่ผ่านมา เปิดตัวสินค้า ส่งออก วันหยุด ผลการเรียน",
];

/// `count` random strings of 1 to 24 units over the Thai block, spaces and
/// zero-width characters, half of the draws from the marks the filters treat.
fn random_thai(seed: i64, count: usize) -> Vec<Vec<u16>> {
    const MARKS: &[u16] = &[
        0x0E40, 0x0E4D, 0x0E32, 0x0E33, 0x0E45, 0x0E24, 0x0E26, 0x0E46, 0x0E48, 0x0E49, 0x0E4A,
        0x0E4B, 0x0E4C, 0x0E34, 0x0E35, 0x0E38, 0x0E31, 0x0E47, 0x200B, 0x200C, 0x200D, 0xFEFF,
        0x0020,
    ];
    let random = JdkRandom::new(seed);
    (0..count)
        .map(|_| {
            (0..1 + random.next_int_bound(24))
                .map(|_| {
                    if random.next_int_bound(2) == 0 {
                        MARKS[random.next_int_bound(MARKS.len() as i32) as usize]
                    } else {
                        0x0E01 + random.next_int_bound(0x5B) as u16
                    }
                })
                .collect()
        })
        .collect()
}

/// The inputs of #747: the rules and random strings.
fn thai_filter_corpus() -> Vec<Vec<u16>> {
    let mut c: Vec<Vec<u16>> = THAI_RULES
        .iter()
        .map(|s| s.encode_utf16().collect())
        .collect();
    c.extend(random_thai(0x0747, 1000));
    c
}

/// `AnalysisOracle.NormalizeFilter`.
#[derive(Debug)]
struct NormalizeFilter(ThaiAnalyzer);

impl TokenFilterLogic for NormalizeFilter {
    fn increment_token(
        &mut self,
        source: &mut AttributeSource,
        input: &mut dyn TokenStream,
    ) -> Result<bool> {
        if !input.increment_token()? {
            return Ok(false);
        }
        let mut term = source
            .get_attribute_interface_mut::<dyn CharTermAttribute>()
            .expect("termAtt");
        let text = self
            .0
            .normalize(analysis_oracle::FIELD, &term.term_string())?
            .utf8_to_string()?;
        let units: Vec<u16> = text.encode_utf16().collect();
        term.copy_buffer(&units, 0, units.len());
        Ok(true)
    }
}

/// #747: the `ThaiAnalyzer` chain, its `normalize`, and each new filter over
/// the rules and random Thai strings.
#[test]
fn oracle_747_thai_filters() {
    let dir = config_dir("th-747");
    let mut o = Oracle::new(thai_filter_corpus());
    o.lucene(LUCENE_10_6_1);
    thai_specs(&mut o, &dir);
    o.spec(Spec::scenario(
        "thai-analyzer-normalize",
        "normalize:org.apache.lucene.analysis.th.ThaiAnalyzer",
        || {
            Ok(Box::new(FnAnalyzer::new(
                "org.apache.lucene.rucene.codec.AnalysisOracle$3",
                |_| {
                    let tokenizer = own(new_keyword_tokenizer());
                    let mut filter =
                        TokenFilter::new(shared(&tokenizer), NormalizeFilter(ThaiAnalyzer::new()));
                    filter
                        .attribute_source_mut()
                        .add_attribute_interface::<dyn CharTermAttribute>()?;
                    Ok(components(tokenizer, sink(filter)))
                },
            )) as Box<dyn Analyzer>)
        },
    ));
    assert_oracle(&o);
}

/// #747: `ThaiCharFilter` gives the same text and the same `correctOffset` at
/// every output offset whether it is read one unit at a time or in blocks;
/// [`oracle_747_thai_filters`] compares the block reads with Lucene.
#[test]
fn thai_char_filter_unit_and_block_reads_agree() {
    let read = |input: &[u16], size: usize| {
        let mut filter =
            ThaiCharFilter::new(Box::new(StringCharReader::from_utf16(input.to_vec())));
        let mut text = Vec::new();
        let mut block = vec![0u16; size];
        loop {
            let n = filter.read(&mut block).expect("read");
            if n == 0 {
                break;
            }
            text.extend_from_slice(&block[..n]);
        }
        let offsets: Vec<i32> = (0..=text.len() as i32)
            .map(|i| filter.correct_offset(i))
            .collect();
        (text, offsets)
    };
    let mut changed = 0;
    for input in thai_filter_corpus() {
        let units = read(&input, 1);
        for size in [2, 3, 7, 1024] {
            assert_eq!(read(&input, size), units, "blocks of {size}: {input:x?}");
        }
        changed += usize::from(units.0 != input);
    }
    assert!(changed > 500, "the filter changes {changed} inputs");
}

/// The user dictionary of #748: words that join tokens of the JDK dictionary,
/// that split one, that end inside one, and one that is a prefix of another.
const USER_WORDS: &str = "# test dictionary\nพารากอน\nคนขับรถ\nภาษาไทย\nมหา\nกรุงเทพ\n\
                          กรุงเทพมหานครอมรรัตน\nประเท\nแมวมา\nกาแฟเย็น\nวิ่ง\n";

/// Words the long texts are drawn from.
const LONG_TEXT_WORDS: &[&str] = &[
    "ภาษา",
    "ไทย",
    "มหาวิทยาลัย",
    "กรุงเทพมหานคร",
    "กรุงเทพมหานครอมรรัตน",
    "ประเทศ",
    "ไป",
    "พารากอน",
    "คนขับรถ",
    "กาแฟ",
    "เย็น",
    "แมว",
    "มาก",
    "วิ่ง",
    "เร็ว",
    "การ",
    "ทดสอบ",
    "โรงเรียน",
    "สวัสดี",
    "ครับ",
    "น้ำ",
    "ข้าว",
    "เขา",
    "เป็น",
    "กัน",
];

/// `count` texts of at least `len` units of random words, joined by a space
/// when `spaces`.
fn long_texts(seed: i64, count: usize, len: usize, spaces: bool) -> Vec<Vec<u16>> {
    let random = JdkRandom::new(seed);
    (0..count)
        .map(|_| {
            let mut text: Vec<u16> = Vec::new();
            while text.len() < len {
                let word =
                    LONG_TEXT_WORDS[random.next_int_bound(LONG_TEXT_WORDS.len() as i32) as usize];
                text.extend(word.encode_utf16());
                if spaces && random.next_int_bound(3) == 0 {
                    text.push(u16::from(b' '));
                }
            }
            text
        })
        .collect()
}

/// #748: the user dictionary and the buffer size of `ThaiTokenizer`, on the
/// same JDK dictionary.
#[test]
fn oracle_748_thai_dictionary_and_buffer_size() {
    assert!(matches!(
        thai_dictionary_source(),
        ThaiDictionarySource::Jdk { .. }
    ));
    let dir = config_dir("th-748");
    std::fs::write(dir.join("userdict.txt"), USER_WORDS).expect("write the user dictionary");
    let mut corpus: Vec<Vec<u16>> = [
        // a word that lengthens a token, inside and at the end of the text
        "ไปพารากอนกัน",
        "ไปพารากอน",
        "พารากอน",
        "เขาเป็นคนขับรถไปพารากอน",
        "ฉันพูดภาษาไทยได้",
        "ดื่มกาแฟเย็นครับ",
        // words that shorten a token or end inside one
        "มหาวิทยาลัย",
        "ไปมหาวิทยาลัยกรุงเทพ",
        "ประเทศไทย ประเทศ",
        "รักแมวมากๆ",
        // a word that is a prefix of another
        "ไปกรุงเทพ",
        "ไปกรุงเทพมหานคร",
        "ไปกรุงเทพมหานครอมรรัตน",
        "กรุงเทพมหานครอมรรัตนโกสินทร์",
        // a word with nothing to match, and Latin text around
        "foo พารากอน bar คนขับรถ. ภาษาไทย!",
        "",
    ]
    .iter()
    .map(|s| s.encode_utf16().collect())
    .collect();
    corpus.extend(long_texts(0x0748, 4, 3300, true));
    corpus.extend(long_texts(0x0749, 4, 3300, false));
    corpus.extend(long_texts(0x074A, 200, 30, true));
    assert!(corpus.iter().filter(|t| t.len() > 3000).count() >= 8);
    let mut o = Oracle::new(corpus);
    o.lucene(LUCENE_10_6_1);
    for dictionary in ["none", "userdict.txt", "customThaiDictionary.txt"] {
        for size in ["1", "16", "1024"] {
            let mut params = vec![("bufferSize", size)];
            if dictionary != "none" {
                params.push(("dictionary", dictionary));
            }
            o.spec(Spec::factories(
                &format!("thai-{dictionary}-{size}"),
                Chain::new().config_dir(&dir).tokenizer("thai", &params),
            ));
        }
    }
    assert_oracle(&o);

    // the dictionaries take part: their dumps differ from those without one
    let dump = o.rust_dump();
    let section = |id: &str| {
        dump.split("spec ")
            .find_map(|s| s.strip_prefix(id))
            .expect("the spec")
            .to_string()
    };
    assert_ne!(
        section("thai-none-1024\n"),
        section("thai-userdict.txt-1024\n")
    );
    assert_ne!(
        section("thai-none-1024\n"),
        section("thai-customThaiDictionary.txt-1024\n")
    );
}

#[test]
fn oracle_467_thai_non_thai_inputs() {
    let dir = config_dir("th");
    let corpus: Vec<Vec<u16>> = task_corpus().into_iter().filter(|i| !has_thai(i)).collect();
    assert!(
        corpus.len() > 200,
        "the non-Thai corpus holds {} inputs",
        corpus.len()
    );
    let mut o = Oracle::new(corpus);
    o.lucene(LUCENE_10_6_1);
    thai_specs(&mut o, &dir);
    assert_oracle(&o);
}

/// The Thai specs on the inputs that hold Thai text, asserted equal: the
/// port's Thai dictionary is the installed JDK's `thai_dict`.
#[test]
fn oracle_467_thai_inputs() {
    assert!(matches!(
        thai_dictionary_source(),
        ThaiDictionarySource::Jdk { .. }
    ));
    let dir = config_dir("th-thai");
    let corpus: Vec<Vec<u16>> = task_corpus().into_iter().filter(|i| has_thai(i)).collect();
    assert!(!corpus.is_empty());
    let mut o = Oracle::new(corpus);
    o.lucene(LUCENE_10_6_1);
    thai_specs(&mut o, &dir);
    assert_oracle(&o);
}

// ---------------------------------------------------------------------------
// #452 en
// ---------------------------------------------------------------------------

#[test]
fn oracle_452_en() {
    let dir = config_dir("en");
    let mut o = Oracle::new(task_corpus());
    o.spec(Spec::analyzer(
        "english-analyzer",
        "org.apache.lucene.analysis.en.EnglishAnalyzer",
        || Ok(Box::new(EnglishAnalyzer::new()) as Box<dyn Analyzer>),
    ))
    .spec(
        Spec::analyzer(
            "english-analyzer-stop",
            "org.apache.lucene.analysis.en.EnglishAnalyzer",
            || {
                Ok(
                    Box::new(EnglishAnalyzer::with_stop_words(CharArraySet::from_iter(
                        ["is", "not", "books"],
                        false,
                    ))) as Box<dyn Analyzer>,
                )
            },
        )
        .arg(Arg::CharSet(vec![
            "is".into(),
            "not".into(),
            "books".into(),
        ])),
    )
    .spec(
        Spec::analyzer(
            "english-analyzer-exclusion",
            "org.apache.lucene.analysis.en.EnglishAnalyzer",
            || {
                Ok(Box::new(EnglishAnalyzer::with_stem_exclusion_set(
                    CharArraySet::from_iter(["the", "a"], true),
                    &CharArraySet::from_iter(["books", "running", "queries"], false),
                )) as Box<dyn Analyzer>)
            },
        )
        .arg(Arg::CharSetIgnoreCase(vec!["the".into(), "a".into()]))
        .arg(Arg::CharSet(vec![
            "books".into(),
            "running".into(),
            "queries".into(),
        ])),
    );
    for (name, filter) in [
        ("minimal", "englishMinimalStem"),
        ("possessive", "englishPossessive"),
        ("kstem", "kStem"),
        ("porter", "porterStem"),
    ] {
        o.spec(chain(
            &format!("{name}-ws"),
            &dir,
            "whitespace",
            &[(filter, &[])],
        ))
        .spec(chain(
            &format!("{name}-std-lower"),
            &dir,
            "standard",
            &[("lowercase", &[]), (filter, &[])],
        ))
        .spec(chain(
            &format!("{name}-keyword-marked"),
            &dir,
            "whitespace",
            &[
                ("lowercase", &[]),
                ("keywordMarker", &[("protected", "protwords.txt")]),
                (filter, &[]),
            ],
        ));
    }
    o.spec(chain(
        "en-full-chain",
        &dir,
        "standard",
        &[
            ("englishPossessive", &[]),
            ("lowercase", &[]),
            ("stop", &[("words", "stopwords.txt")]),
            ("stemmerOverride", &[("dictionary", "stemdict.txt")]),
            ("kStem", &[]),
            ("porterStem", &[]),
        ],
    ))
    .spec(Spec::custom(
        "en-custom",
        Chain::new()
            .config_dir(&dir)
            .tokenizer("standard", &[])
            .filter("englishPossessive", &[])
            .filter("lowercase", &[])
            .filter("englishMinimalStem", &[]),
    ));
    assert_oracle(&o);
}

// ---------------------------------------------------------------------------
// #453 synonym and synonym.word2vec
// ---------------------------------------------------------------------------

/// A synonym-factory variant: its id, tokenizer and parameters.
type Variant<'a> = (&'a str, &'a str, Vec<(&'a str, &'a str)>);

#[test]
fn oracle_453_synonym() {
    let dir = config_dir("syn");
    let mut o = Oracle::new(task_corpus());
    for factory in ["synonym", "synonymGraph"] {
        let variants: [Variant; 9] = [
            ("solr", "whitespace", vec![("synonyms", "solr-syns.txt")]),
            (
                "solr-noexpand",
                "whitespace",
                vec![("synonyms", "solr-syns.txt"), ("expand", "false")],
            ),
            (
                "solr-ignorecase",
                "whitespace",
                vec![("synonyms", "solr-syns.txt"), ("ignoreCase", "true")],
            ),
            (
                "solr-lucene-file",
                "whitespace",
                vec![("synonyms", "synonyms.txt"), ("format", "solr")],
            ),
            (
                "wordnet",
                "whitespace",
                vec![("synonyms", "wordnet-syns.txt"), ("format", "wordnet")],
            ),
            (
                "wordnet-noexpand-ic",
                "whitespace",
                vec![
                    ("synonyms", "synonyms-wordnet.txt"),
                    ("format", "wordnet"),
                    ("expand", "false"),
                    ("ignoreCase", "true"),
                ],
            ),
            (
                "tokenizer-factory",
                "standard",
                vec![
                    ("synonyms", "solr-syns.txt"),
                    (
                        "tokenizerFactory",
                        "org.apache.lucene.analysis.core.WhitespaceTokenizerFactory",
                    ),
                    ("ignoreCase", "true"),
                ],
            ),
            (
                "analyzer",
                "standard",
                vec![
                    ("synonyms", "solr-syns.txt"),
                    ("analyzer", "org.apache.lucene.analysis.core.SimpleAnalyzer"),
                ],
            ),
            (
                "analyzer-cjk",
                "standard",
                vec![
                    ("synonyms", "synonyms2.txt"),
                    ("analyzer", "org.apache.lucene.analysis.cjk.CJKAnalyzer"),
                ],
            ),
        ];
        for (name, tokenizer, params) in &variants {
            o.spec(chain(
                &format!("{factory}-{name}"),
                &dir,
                tokenizer,
                &[(factory, params.as_slice())],
            ));
        }
        o.spec(chain(
            &format!("{factory}-lower"),
            &dir,
            "standard",
            &[
                ("lowercase", &[]),
                (factory, &[("synonyms", "solr-syns.txt")]),
            ],
        ));
    }
    o.spec(chain(
        "synonymGraph-flatten",
        &dir,
        "whitespace",
        &[
            ("synonymGraph", &[("synonyms", "solr-syns.txt")]),
            ("flattenGraph", &[]),
        ],
    ))
    .spec(Spec::custom(
        "synonym-custom",
        Chain::new()
            .config_dir(&dir)
            .tokenizer("standard", &[])
            .filter("lowercase", &[])
            .filter("synonymGraph", &[("synonyms", "solr-syns.txt")])
            .filter("flattenGraph", &[]),
    ));
    assert_oracle(&o);
}

#[test]
fn oracle_453_word2vec() {
    let dir = config_dir("w2v");
    let mut o = Oracle::new(task_corpus());
    for (name, params) in [
        ("default", vec![("model", "word2vec-model.zip")]),
        (
            "07-3",
            vec![
                ("model", "word2vec-model.zip"),
                ("minAcceptedSimilarity", "0.7"),
                ("maxSynonymsPerTerm", "3"),
            ],
        ),
        (
            "05-10-dl4j",
            vec![
                ("model", "word2vec-model.zip"),
                ("format", "dl4j"),
                ("minAcceptedSimilarity", "0.5"),
                ("maxSynonymsPerTerm", "10"),
            ],
        ),
    ] {
        o.spec(chain(
            &format!("word2vec-{name}-ws"),
            &dir,
            "whitespace",
            &[("Word2VecSynonym", params.as_slice())],
        ))
        .spec(chain(
            &format!("word2vec-{name}-std-lower"),
            &dir,
            "standard",
            &[("lowercase", &[]), ("Word2VecSynonym", params.as_slice())],
        ));
    }
    assert_oracle(&o);
}
