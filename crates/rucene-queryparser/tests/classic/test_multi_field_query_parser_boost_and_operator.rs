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

//! Port of `TestMultiFieldQueryParserBoostAndOperator.java` (Lucene 10.6.1):
//! reproduces and guards against a bug GITHUB#16441 in `QueryParserBase`.

use std::collections::HashMap;
use std::sync::Arc;

use randomizedtesting::jdk::reflect::Class;
use randomizedtesting::junit::Assert;
use rucene::analysis::standard::StandardAnalyzer;
use rucene::error::Result;
use rucene_queryparser::classic::multi_field_query_parser::MultiFieldQueryParser;
use rucene_queryparser::classic::query_parser::Operator;
use rucene_queryparser::classic::query_parser_base::{escape, QueryParserBaseOps};

use crate::qp_support::core_support::{class, test};
use crate::qp_support::{assert_str_eq, jdk_default_hooks, to_s};

/// `TestMultiFieldQueryParserBoostAndOperator`.
pub fn class_def() -> Arc<Class> {
    let mut methods = jdk_default_hooks();
    methods.extend([
        test(
            "testSingleTermMultiTermPathWithBoostKeepsShouldClauses",
            test_single_term_multi_term_path_with_boost_keeps_should_clauses,
        ),
        test(
            "testSingleTermMultiTermPathWithoutBoostIsUnaffected",
            test_single_term_multi_term_path_without_boost_is_unaffected,
        ),
        test(
            "testMultiTermStillJoinedWithDefaultOperator",
            test_multi_term_still_joined_with_default_operator,
        ),
        test(
            "testMultiTermWithBoostStillJoinedWithDefaultOperator",
            test_multi_term_with_boost_still_joined_with_default_operator,
        ),
        test(
            "testSingleTermMultiTermPathWithPrefixQueryKeepsShouldClauses",
            test_single_term_multi_term_path_with_prefix_query_keeps_should_clauses,
        ),
    ]);
    class(
        "org.apache.lucene.queryparser.classic.TestMultiFieldQueryParserBoostAndOperator",
        methods,
    )
}

fn fields() -> Vec<String> {
    vec!["field1".to_string(), "field2".to_string()]
}

fn boosted_parser() -> Result<MultiFieldQueryParser> {
    MultiFieldQueryParser::with_boosts(
        fields(),
        Some(Arc::new(StandardAnalyzer::new())),
        Some(HashMap::from([("field1".to_string(), 2.0f32)])),
    )
}

fn plain_parser() -> Result<MultiFieldQueryParser> {
    MultiFieldQueryParser::new(fields(), Some(Arc::new(StandardAnalyzer::new())))
}

/// The original bug: a single analyzed term, boosted on one field, under AND.
fn test_single_term_multi_term_path_with_boost_keeps_should_clauses() -> Result<()> {
    let mut parser = boosted_parser()?;
    let query_text = escape("hello !");

    parser.set_default_operator(Operator::Or);
    assert_str_eq(
        "(field1:hello)^2.0 field2:hello",
        &to_s(&*parser.parse(&query_text)?),
    );

    parser.set_default_operator(Operator::And);
    assert_str_eq(
        "(field1:hello)^2.0 field2:hello",
        &to_s(&*parser.parse(&query_text)?),
    );
    Ok(())
}

/// Same scenario without a boost map: must remain unaffected.
fn test_single_term_multi_term_path_without_boost_is_unaffected() -> Result<()> {
    let mut parser = plain_parser()?;
    let query_text = escape("hello !");

    parser.set_default_operator(Operator::And);
    assert_str_eq(
        "field1:hello field2:hello",
        &to_s(&*parser.parse(&query_text)?),
    );
    Ok(())
}

/// Regression guard: genuine multi-term input under AND must still get the
/// per-position "+" joining.
fn test_multi_term_still_joined_with_default_operator() -> Result<()> {
    let mut parser = plain_parser()?;

    parser.set_default_operator(Operator::Or);
    assert_str_eq(
        "(field1:firstterm field2:firstterm) (field1:secondterm field2:secondterm)",
        &to_s(&*parser.parse("firstterm secondterm")?),
    );

    parser.set_default_operator(Operator::And);
    assert_str_eq(
        "+(field1:firstterm field2:firstterm) +(field1:secondterm field2:secondterm)",
        &to_s(&*parser.parse("firstterm secondterm")?),
    );
    Ok(())
}

/// Same multi-term case with boosts, to make sure the per-position groups
/// keep their boost.
fn test_multi_term_with_boost_still_joined_with_default_operator() -> Result<()> {
    let mut parser = boosted_parser()?;

    parser.set_default_operator(Operator::And);
    assert_str_eq(
        "+((field1:firstterm)^2.0 field2:firstterm) +((field1:secondterm)^2.0 field2:secondterm)",
        &to_s(&*parser.parse("firstterm secondterm")?),
    );
    Ok(())
}

/// Regression guard: a per-field leaf other than a term query is passed
/// through with its original SHOULD occur rather than forced to MUST.
fn test_single_term_multi_term_path_with_prefix_query_keeps_should_clauses() -> Result<()> {
    let mut parser = plain_parser()?;
    // Two escaped, whitespace-separated tokens that the analyzer reduces to a
    // single analyzed term, forcing the MultiTerm grammar path.
    let query_text = format!("{} {}", escape("hel*"), escape("!"));

    parser.set_default_operator(Operator::And);
    let q = parser.parse(&query_text)?;

    // Whatever the exact rendering, the two fields must remain an optional
    // disjunction (no leading "+" on either field clause).
    let s = to_s(&*q);
    Assert::assert_false_msg(
        &format!("expected no forced MUST on field clauses: {s}"),
        s.starts_with('+'),
    );
    Ok(())
}
