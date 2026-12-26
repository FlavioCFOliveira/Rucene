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

//! The protected `getMultiFieldQuery(List)` and
//! `getMultiTermPositionQuery(List)` of Lucene 10.6.1's
//! `MultiFieldQueryParser` can be overridden: a type standing for a Java
//! subclass embeds the parser, overrides both, and the inherited methods call
//! its versions.

use std::sync::Arc;

use rucene::analysis::standard::StandardAnalyzer;
use rucene::error::Result;
use rucene::search::{DisjunctionMaxQuery, Query};
use rucene::util::query_builder::{QueryBuilder, QueryBuilderOps};
use rucene_queryparser::charstream::char_stream::CharStream;
use rucene_queryparser::classic::multi_field_query_parser::{
    self as mfqp, MultiFieldQueryParser, MultiFieldQueryParserOps,
};
use rucene_queryparser::classic::query_parser::{self, Operator, QueryParser, QueryParserOps};
use rucene_queryparser::classic::query_parser_base::{QueryParserBase, QueryParserBaseOps};
use rucene_queryparser::classic::query_parser_constants::QueryParserConstants;

type Q = Option<Arc<dyn Query>>;

/// `class DisMaxParser extends MultiFieldQueryParser`: field alternatives
/// become a `DisjunctionMaxQuery`, and term positions one too, with another
/// tie breaker.
struct DisMaxParser {
    parser: MultiFieldQueryParser,
    /// The sizes `getMultiFieldQuery` received.
    field_calls: Vec<usize>,
    /// The sizes `getMultiTermPositionQuery` received.
    position_calls: Vec<usize>,
}

impl QueryParserConstants for DisMaxParser {}

impl QueryBuilderOps for DisMaxParser {
    fn query_builder(&self) -> &QueryBuilder {
        self.parser.query_builder()
    }
}

impl QueryParserOps for DisMaxParser {
    fn query_parser(&self) -> &QueryParser {
        self.parser.query_parser()
    }

    fn query_parser_mut(&mut self) -> &mut QueryParser {
        self.parser.query_parser_mut()
    }
}

impl MultiFieldQueryParserOps for DisMaxParser {
    fn multi_field_query_parser(&self) -> &MultiFieldQueryParser {
        &self.parser
    }

    fn multi_field_query_parser_mut(&mut self) -> &mut MultiFieldQueryParser {
        &mut self.parser
    }

    fn get_multi_field_query(&mut self, queries: Vec<Q>) -> Result<Q> {
        self.field_calls.push(queries.len());
        Ok(Some(Arc::new(DisjunctionMaxQuery::new(
            queries.into_iter().flatten().collect(),
            0.25,
        )?)))
    }

    fn get_multi_term_position_query(&mut self, groups: Vec<Arc<dyn Query>>) -> Result<Q> {
        self.position_calls.push(groups.len());
        Ok(Some(Arc::new(DisjunctionMaxQuery::new(groups, 0.5)?)))
    }
}

impl QueryParserBaseOps for DisMaxParser {
    fn query_parser_base(&self) -> &QueryParserBase {
        self.parser.query_parser_base()
    }

    fn query_parser_base_mut(&mut self) -> &mut QueryParserBase {
        self.parser.query_parser_base_mut()
    }

    fn re_init(&mut self, stream: Box<dyn CharStream>) {
        query_parser::re_init(self, stream);
    }

    fn top_level_query(&mut self, field: Option<&str>) -> Result<Q> {
        query_parser::top_level_query(self, field.map(str::to_string))
    }

    fn set_auto_generate_phrase_queries(&mut self, value: bool) -> Result<()> {
        query_parser::set_auto_generate_phrase_queries(self, value)
    }

    fn get_field_query_with_slop(&mut self, f: Option<&str>, text: &str, slop: i32) -> Result<Q> {
        mfqp::get_field_query_with_slop(self, f, text, slop)
    }

    fn get_field_query(&mut self, f: Option<&str>, text: &str, quoted: bool) -> Result<Q> {
        mfqp::get_field_query(self, f, text, quoted)
    }

    fn get_fuzzy_query(&mut self, f: Option<&str>, term: &str, min_similarity: f32) -> Result<Q> {
        mfqp::get_fuzzy_query(self, f, term, min_similarity)
    }

    fn get_prefix_query(&mut self, f: Option<&str>, term: &str) -> Result<Q> {
        mfqp::get_prefix_query(self, f, term)
    }

    fn get_wildcard_query(&mut self, f: Option<&str>, term: &str) -> Result<Q> {
        mfqp::get_wildcard_query(self, f, term)
    }

    fn get_range_query(
        &mut self,
        f: Option<&str>,
        part1: Option<&str>,
        part2: Option<&str>,
        start_inclusive: bool,
        end_inclusive: bool,
    ) -> Result<Q> {
        mfqp::get_range_query(self, f, part1, part2, start_inclusive, end_inclusive)
    }

    fn get_regexp_query(&mut self, f: Option<&str>, term: &str) -> Result<Q> {
        mfqp::get_regexp_query(self, f, term)
    }
}

/// Parses `text` and returns the query's text with the sizes each override
/// received.
fn parse(text: &str) -> (String, Vec<usize>, Vec<usize>) {
    let mut p = DisMaxParser {
        parser: MultiFieldQueryParser::new(
            vec!["a".to_string(), "b".to_string()],
            Some(Arc::new(StandardAnalyzer::new())),
        )
        .unwrap(),
        field_calls: Vec::new(),
        position_calls: Vec::new(),
    };
    p.set_default_operator(Operator::And);
    let q = p.parse(text).unwrap();
    (q.to_query_string(""), p.field_calls, p.position_calls)
}

/// Every method that searches all the fields asks the overridden
/// `getMultiFieldQuery`.
#[test]
fn an_overridden_get_multi_field_query_is_used() {
    for (text, expected) in [
        ("one", "(a:one | b:one)~0.25"),
        ("\"one two\"", "(a:\"one two\" | b:\"one two\")~0.25"),
        ("\"one two\"~3", "(a:\"one two\"~3 | b:\"one two\"~3)~0.25"),
        ("one~1", "(a:one~1 | b:one~1)~0.25"),
        ("on*", "(a:on* | b:on*)~0.25"),
        ("o?e", "(a:o?e | b:o?e)~0.25"),
        ("[a TO c]", "(a:[a TO c] | b:[a TO c])~0.25"),
        ("/on.*/", "(a:/on.*/ | b:/on.*/)~0.25"),
    ] {
        let (query, fields, positions) = parse(text);
        assert_eq!(expected, query, "{text}");
        assert_eq!(vec![2], fields, "{text}");
        assert!(positions.is_empty(), "{text}");
    }
}

/// Several analyzed terms of one call go to the overridden
/// `getMultiTermPositionQuery`, one group per term.
#[test]
fn an_overridden_get_multi_term_position_query_is_used() {
    for text in ["one two three", "one-two-three"] {
        let (query, fields, positions) = parse(text);
        assert_eq!(
            "((a:one b:one) | (a:two b:two) | (a:three b:three))~0.5", query,
            "{text}"
        );
        assert!(fields.is_empty(), "{text}");
        assert_eq!(vec![3], positions, "{text}");
    }
}
