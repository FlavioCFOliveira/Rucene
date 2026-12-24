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

//! Differential test of `java.text.SimpleDateFormat` (`src/jdk/`) against
//! JDK 25, which runs `tests/fixtures/java-dates/JavaDatesOracle.java` over
//! the same cases: the names `z` and `zzzz` print, week dates (`Y`, `w`, `u`)
//! printed and parsed, lenient and strict, over Gregorian, Buddhist and
//! Japanese calendars, `getWeekYear` and `setWeekDate` around the Gregorian
//! cutover, the standalone month forms, the setters and
//! `DecimalFormat.toPattern`. The cases are the fixed ones of each test and
//! seeded random ones.

#[path = "../../../tests/jvm_fixture/mod.rs"]
mod jvm_fixture;

use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

use rucene::error::Result;
use rucene_queryparser::jdk::calendar::Calendar;
use rucene_queryparser::jdk::date::Date;
use rucene_queryparser::jdk::decimal_format::DecimalFormat;
use rucene_queryparser::jdk::format::ParsePosition;
use rucene_queryparser::jdk::locale::Locale;
use rucene_queryparser::jdk::number_format::{get_integer_instance, get_number_instance};
use rucene_queryparser::jdk::simple_date_format::SimpleDateFormat;
use rucene_queryparser::jdk::time_zone::TimeZone;
use rucene_test_framework::util::java_exceptions::java_class_name;

const LOCALES: &[&str] = &[
    "en-US",
    "en-GB",
    "und",
    "pt-PT",
    "pt-BR",
    "de-DE",
    "fr-FR",
    "fr-CA",
    "ru-RU",
    "pl-PL",
    "cs-CZ",
    "fi-FI",
    "el-GR",
    "ca-ES",
    "uk-UA",
    "hr-HR",
    "ja-JP",
    "zh-CN",
    "zh-TW",
    "ko-KR",
    "ar-EG",
    "ar-SA",
    "fa-IR",
    "he-IL",
    "hi-IN",
    "th-TH",
    "vi-VN",
    "tr-TR",
    "lt-LT",
    "sv-SE",
    "hu-HU",
    "eu-ES",
    "mn-MN",
    "my-MM",
    "en-US-u-ca-buddhist",
    "ja-JP-u-ca-japanese",
    "th-TH-u-nu-thai",
    "de-DE-u-ca-iso8601",
    "en-US-u-ca-japanese",
    "fr-FR-u-rg-uszzzz",
];

const ZONES: &[&str] = &[
    "GMT",
    "UTC",
    "GMT+05:30",
    "GMT-08:00",
    "SystemV/AST4",
    "America/New_York",
    "Europe/Lisbon",
    "Asia/Tokyo",
    "Asia/Kolkata",
    "Australia/Lord_Howe",
    "America/Sao_Paulo",
    "Africa/Casablanca",
    "EST5EDT",
    "Asia/Riyadh",
];

const PATTERNS: &[&str] = &[
    "z",
    "zzzz",
    "Z",
    "X",
    "XXX",
    "yyyy-MM-dd HH:mm:ss.SSS z",
    "yyyy-MM-dd zzzz",
    "YYYY-'W'ww-u",
    "YYYY-'W'ww-EEE",
    "YYYY ww",
    "YYYY-ww-u HH",
    "u",
    "MMMM",
    "MMM",
    "LLLL",
    "LLL",
    "MMMMM",
    "d MMMM yyyy",
    "d MMM y",
    "LLLL yyyy",
    "G y",
    "GGGG yyyy MMMM d",
    "EEEE",
    "EEE, d MMM yyyy",
    "h:mm a",
    "K a",
    "k",
    "D yyyy",
    "F W MM yyyy",
    "yyyyMMdd",
    "yyyyMMddHHmmss",
    "''yyyy''",
    "E u YYYY w",
    "y-M-d G",
    "EEEE d. MMMM yyyy G HH:mm zzzz",
];

/// The cutover, its neighbourhood, the ends of years, and far dates.
const DATES: &[i64] = &[
    0,
    -1,
    1_704_067_199_999,
    1_704_067_200_000,
    1_735_603_200_000,
    1_719_835_200_000,
    1_451_606_400_000,
    1_230_768_000_000,
    -12_219_292_800_000,
    -12_219_292_800_001,
    -12_212_640_000_000,
    -12_244_089_600_000,
    -62_135_769_600_000,
    -65_000_000_000_000,
    -2_208_988_800_000,
    -1_812_153_600_000,
    253_402_300_799_999,
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }

    /// A fixed date, or one of the years 1 to 2300, dense around the cutover.
    fn date(&mut self) -> i64 {
        const DAY: i64 = 86_400_000;
        match self.below(4) {
            0 => DATES[self.below(DATES.len())],
            1 => -12_219_292_800_000 + (self.below(800) as i64 - 400) * DAY,
            2 => (self.next() % 72_000_000_000_000) as i64 - 62_000_000_000_000,
            _ => (self.next() % 4_000_000_000_000) as i64 - 1_000_000_000_000,
        }
    }
}

fn escape(s: &str) -> String {
    s.encode_utf16().fold(String::new(), |mut out, unit| {
        match u8::try_from(unit) {
            Ok(b) if (0x20..=0x7e).contains(&b) && b != b'\\' => out.push(char::from(b)),
            _ => write!(out, "\\u{unit:04x}").expect("a String takes any text"),
        }
        out
    })
}

fn unescape(s: &str) -> String {
    let mut units: Vec<u16> = Vec::new();
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if c == '\\' {
            units.push(u16::from_str_radix(&rest[2..6], 16).expect("an escape"));
            rest = &rest[6..];
        } else {
            units.push(c as u16);
            rest = &rest[1..];
        }
    }
    String::from_utf16(&units).expect("a case holds whole characters")
}

fn format(locale: &str, zone: &str, pattern: &str) -> Result<SimpleDateFormat> {
    let format = SimpleDateFormat::new(pattern, &Locale::builder_from_language_tag(locale)?)?;
    format.set_time_zone(&TimeZone::get_time_zone(zone));
    Ok(format)
}

fn calendar(locale: &str, zone: &str) -> Result<Calendar> {
    Calendar::get_instance(
        &TimeZone::get_time_zone(zone),
        &Locale::builder_from_language_tag(locale)?,
    )
}

fn parse(format: &SimpleDateFormat, text: &str) -> String {
    let mut pos = ParsePosition::new(0);
    let date = match format.parse_position(text, &mut pos) {
        Ok(Some(date)) => date.get_time().to_string(),
        Ok(None) => "null".to_string(),
        Err(e) => java_class_name(&e),
    };
    format!(
        "{},{},{date},{}",
        pos.get_index(),
        pos.get_error_index(),
        format.get_time_zone().get_id()
    )
}

/// `JavaDatesOracle.run`.
fn run(f: &[&str]) -> Result<String> {
    Ok(match f[0] {
        "R" => {
            let pattern = unescape(f[3]);
            let date = Date::new(f[4].parse().unwrap());
            let text = format(f[1], f[2], &pattern)?.format(date)?;
            let strict = format(f[1], f[2], &pattern)?;
            strict.set_lenient(false);
            format!(
                "{}|{}|{}",
                escape(&text),
                parse(&format(f[1], f[2], &pattern)?, &text),
                parse(&strict, &text)
            )
        }
        "P" => {
            let format = format(f[1], f[2], &unescape(f[4]))?;
            format.set_lenient(f[3] == "true");
            parse(&format, &unescape(f[5]))
        }
        "W" => {
            let mut c = calendar(f[1], f[2])?;
            c.set_time_in_millis(f[3].parse().unwrap());
            c.get_week_year()?.to_string()
        }
        "S" => {
            let mut c = calendar(f[1], f[2])?;
            c.set_time_in_millis(0);
            c.set_lenient(f[6] == "true");
            let [year, week, day] = [3, 4, 5].map(|i| f[i].parse().unwrap());
            c.set_week_date(year, week, day)?;
            c.get_time_in_millis()?.to_string()
        }
        "D" => {
            let symbols = get_number_instance(&Locale::us())?
                .get_decimal_format_symbols()
                .clone();
            escape(&DecimalFormat::new(&unescape(f[1]), symbols)?.to_pattern())
        }
        "C" => {
            let mut s = format(f[1], f[2], &unescape(f[3]))?;
            let locale = Locale::builder_from_language_tag(f[1])?;
            let date = Date::new(f[4].parse().unwrap());
            s.set_calendar(Calendar::new_gregorian(
                &TimeZone::get_time_zone(f[2]),
                &locale,
            )?)?;
            s.set_number_format(get_integer_instance(&Locale::builder_from_language_tag(
                f[5],
            )?)?);
            s.set_2_digit_year_start(date)?;
            let text = s.format(date)?;
            format!(
                "{}|{}|{}",
                escape(&text),
                s.get_2_digit_year_start().get_time(),
                parse(&s, &text)
            )
        }
        other => panic!("unknown case {other}"),
    })
}

fn compare(cases: &[String]) {
    let file = std::env::temp_dir().join(format!(
        "rucene-dates-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::write(&file, cases.join("\n")).expect("write the cases");
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/java-dates/JavaDatesOracle.java");
    let output = jvm_fixture::launch(
        Command::new("java")
            .args(["-Xmx1g", "-Duser.language=en", "-Duser.country=US"])
            .arg(source)
            .arg(&file),
    )
    .output()
    .expect("a JDK 25 is required to run the date oracle");
    std::fs::remove_file(&file).expect("remove the cases");
    assert!(
        output.status.success(),
        "JavaDatesOracle failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).expect("the oracle prints ASCII");
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("25"), "the oracle is JDK 25");
    let answers: Vec<&str> = lines.collect();
    assert_eq!(answers.len(), cases.len());
    let mut differences = Vec::new();
    for (case, java) in cases.iter().zip(answers) {
        let fields: Vec<&str> = case.split('\t').collect();
        let rust = run(&fields).unwrap_or_else(|e| format!("ERR {}", java_class_name(&e)));
        if rust != java {
            differences.push(format!("{case}\n  java {java}\n  rust {rust}"));
        }
    }
    assert!(
        differences.is_empty(),
        "{} of {} cases differ from JDK 25:\n{}",
        differences.len(),
        cases.len(),
        differences[..differences.len().min(40)].join("\n")
    );
}

/// `z` and `zzzz` print the names of the zone, `GMT+05:30` for a custom one.
#[test]
fn zone_names_equal_jdk_25() {
    let mut cases = Vec::new();
    for locale in LOCALES {
        for zone in ZONES {
            for pattern in ["z", "zzzz"] {
                for date in [1_704_067_200_000_i64, 1_719_835_200_000] {
                    cases.push(format!("R\t{locale}\t{zone}\t{pattern}\t{date}"));
                }
            }
        }
    }
    compare(&cases);
}

/// A zone without names prints the GMT format of the locale. A JVM keeps the
/// text of the first locale that asks, so each locale has its own.
#[test]
fn nameless_zones_equal_jdk_25() {
    for locale in ["en-US", "fr-FR", "fi-FI", "hr-HR", "ar-EG", "my-MM"] {
        let date = 1_704_067_200_000_i64;
        compare(&[
            format!("R\t{locale}\tEtc/GMT+3\tz\t{date}"),
            format!("R\t{locale}\tEtc/GMT-14\tzzzz\t{date}"),
        ]);
    }
}

/// Every pattern over every locale, at random dates and zones.
#[test]
fn formats_and_parses_equal_jdk_25() {
    let mut rng = Rng(41);
    let mut cases = Vec::new();
    for locale in LOCALES {
        for pattern in PATTERNS {
            for _ in 0..4 {
                let (zone, date) = (rng.pick(ZONES), rng.date());
                cases.push(format!("R\t{locale}\t{zone}\t{pattern}\t{date}"));
            }
        }
    }
    compare(&cases);
}

/// Week dates read from text, with a day of the week out of its range.
#[test]
fn parsed_week_dates_equal_jdk_25() {
    let mut rng = Rng(42);
    let mut cases = Vec::new();
    for locale in [
        "en-US",
        "de-DE",
        "th-TH",
        "ja-JP-u-ca-japanese",
        "de-DE-u-ca-iso8601",
    ] {
        for lenient in [true, false] {
            for text in [
                "2024-W01-1",
                "2024-W01-0",
                "2024-W01-8",
                "2024-W53-7",
                "2020-W53-7",
                "2024-W00-3",
                "2024-W54-1",
                "1582-W41-5",
                "1582-W42-1",
                "1583-W01-1",
                "2024-W10-15",
                "2567-W01-1",
                "2024-W10--1",
                "2024-W10--9",
                "0001-W01-1",
                "2024-W1-1",
                "24-W10-3",
            ] {
                cases.push(format!("P\t{locale}\tGMT\t{lenient}\tYYYY-'W'ww-u\t{text}"));
            }
            for (pattern, text) in [
                ("YYYY", "2024"),
                ("YYYY ww", "2024 7"),
                ("YYYY u", "2024 3"),
            ] {
                cases.push(format!(
                    "P\t{locale}\tAsia/Tokyo\t{lenient}\t{pattern}\t{text}"
                ));
            }
            for _ in 0..60 {
                let (year, week, day) = (1 + rng.below(3000), rng.below(56), rng.below(16));
                let zone = rng.pick(ZONES);
                cases.push(format!(
                    "P\t{locale}\t{zone}\t{lenient}\tYYYY-'W'ww-u\t{year:04}-W{week:02}-{day}"
                ));
            }
        }
    }
    compare(&cases);
}

/// `getWeekYear` of every day of 1582 and 1583 and of random days, and
/// `setWeekDate`.
#[test]
fn week_years_equal_jdk_25() {
    let mut rng = Rng(43);
    let mut cases = Vec::new();
    for locale in [
        "en-US",
        "de-DE",
        "th-TH",
        "de-DE-u-ca-iso8601",
        "ja-JP-u-ca-japanese",
    ] {
        for day in -300..460_i64 {
            let millis = -12_219_292_800_000 + day * 86_400_000;
            cases.push(format!("W\t{locale}\tGMT\t{millis}"));
        }
        for _ in 0..500 {
            let (zone, date) = (rng.pick(ZONES), rng.date());
            cases.push(format!("W\t{locale}\t{zone}\t{date}"));
        }
        for _ in 0..500 {
            let (year, week, day) = (1 + rng.below(2600), rng.below(56), rng.below(9));
            let (zone, lenient) = (rng.pick(ZONES), rng.below(2) == 0);
            cases.push(format!(
                "S\t{locale}\t{zone}\t{year}\t{week}\t{day}\t{lenient}"
            ));
        }
    }
    compare(&cases);
}

/// `setCalendar`, `setNumberFormat` and `set2DigitYearStart`.
#[test]
fn setters_equal_jdk_25() {
    let mut rng = Rng(44);
    let mut cases = Vec::new();
    for locale in LOCALES {
        for pattern in [
            "dd/MM/yy",
            "d MMMM yyyy G",
            "yy-M-d HH",
            "EEE yy",
            "YYYY-'W'ww-u",
        ] {
            for _ in 0..3 {
                let (zone, date, other) = (rng.pick(ZONES), rng.date(), rng.pick(LOCALES));
                cases.push(format!("C\t{locale}\t{zone}\t{pattern}\t{date}\t{other}"));
            }
        }
    }
    compare(&cases);
}

/// `DecimalFormat.toPattern` of patterns of every construct.
#[test]
fn decimal_patterns_equal_jdk_25() {
    let mut rng = Rng(45);
    let mut cases: Vec<String> = [
        "",
        "0",
        "#",
        "#,##0",
        "#,##0.###",
        "#,##0.00;(#,##0.00)",
        "0.#",
        "0.",
        "#.",
        ".0",
        "00000",
        "#,####",
        "#,##,##0",
        "0.00E0",
        "##0.##E00",
        "#0%",
        "#0\u{2030}",
        "'#'0",
        "'a''b'0",
        "a''0",
        "\u{a4}0",
        "\u{a4}\u{a4} 0.00",
        "0;-0",
        "0;'-'0",
        "0 'x;y'",
        "-0",
        "0-",
        "0;0-",
        "x0y;z0w",
        "'",
        "0;",
        "0'",
        "0,0.0,0",
        "#0#",
        "0.0#0",
        "1",
        "-#",
        "0E",
        "#E0",
        "0 %%",
    ]
    .iter()
    .map(|p| format!("D\t{}", escape(p)))
    .collect();
    const PIECES: &[&str] = &[
        "#", "0", "#,##0", ".", ".00", ".0#", "E0", "E00", "%", "\u{2030}", "\u{a4}", "'x'", "''",
        "'#'", "-", ";", "a", " ", "(", ")", ",",
    ];
    for _ in 0..4000 {
        let pattern: String = (0..1 + rng.below(6)).map(|_| rng.pick(PIECES)).collect();
        cases.push(format!("D\t{}", escape(&pattern)));
    }
    compare(&cases);
}
