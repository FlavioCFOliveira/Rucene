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

//! The query parsers close the token stream when it fails.

#[path = "../../../tests/failing_analyzer/mod.rs"]
mod failing_analyzer;

use failing_analyzer::{check_analyzer, check_analyzer_closes};
use rucene_queryparser::flexible::standard::standard_query_parser::StandardQueryParser;
use rucene_queryparser::xml::core_parser::CoreParserOps;
use rucene_queryparser::xml::core_plus_queries_parser::CorePlusQueriesParser;

/// `AnalyzerQueryNodeProcessor` closes the source in a try-with-resources and
/// the `CachingTokenFilter` around it in a `finally`, so the stream twice.
#[test]
fn the_standard_query_parser_closes_the_stream() {
    check_analyzer_closes("StandardQueryParser.parse", 2, |analyzer| {
        StandardQueryParser::with_analyzer(Some(analyzer))
            .parse("text", Some("f"))
            .map(drop)
    });
}

/// `SpanOrTermsBuilder`, `TermsQueryBuilder` and `LikeThisQueryBuilder`.
#[test]
fn the_xml_builders_close_the_stream() {
    for xml in [
        r#"<SpanOrTerms fieldName="f">text</SpanOrTerms>"#,
        r#"<TermsQuery fieldName="f">text</TermsQuery>"#,
        r#"<LikeThisQuery fieldNames="f" stopWords="a">text</LikeThisQuery>"#,
    ] {
        check_analyzer(xml, |analyzer| {
            CorePlusQueriesParser::new(Some("f".to_string()), Some(analyzer))
                .parse(&mut xml.as_bytes())
                .map(drop)
        });
    }
}
