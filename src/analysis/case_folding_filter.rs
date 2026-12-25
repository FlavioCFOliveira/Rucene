//! Case folding token filter ported from
//! `org.apache.lucene.analysis.CaseFoldingFilter` (since Lucene 10.6.0).
//!
//! The filter folds the term text of each token in place with
//! [`simple_case_fold`], Java's `CharacterUtils.simpleCaseFold`: Unicode's
//! simple, one-for-one [case folding
//! mappings](https://www.unicode.org/Public/latest/ucd/CaseFolding.txt).

#![deny(unsafe_code)]

use std::fmt::Debug;

use crate::analysis::character_utils::simple_case_fold;
use crate::analysis::tokenattributes::{CharTermAttribute, PackedTokenAttributeImpl};
use crate::analysis::{AttributeHandle, TokenFilter, TokenFilterLogic, TokenStream};
use crate::error::Result;
use crate::util::attribute::AttributeSource;

/// Normalizes token text by applying Unicode simple case folding.
///
/// Equivalent to `org.apache.lucene.analysis.CaseFoldingFilter`.
#[derive(Debug)]
pub struct CaseFoldingFilterLogic {
    /// `private final CharTermAttribute termAtt = addAttribute(CharTermAttribute.class)`.
    term_att: AttributeHandle<dyn CharTermAttribute>,
}

impl CaseFoldingFilterLogic {
    /// Creates the logic of a filter whose source is `source`, adding the
    /// `CharTermAttribute` its field holds.
    ///
    /// # Errors
    ///
    /// What the source's attribute factory raises for an interface it cannot
    /// implement, as Java's `addAttribute` throws.
    pub fn new(source: &mut AttributeSource) -> Result<Self> {
        Ok(Self {
            term_att: AttributeHandle::add(source)?,
        })
    }
}

impl TokenFilterLogic for CaseFoldingFilterLogic {
    fn increment_token(
        &mut self,
        _source: &mut AttributeSource,
        input: &mut dyn TokenStream,
    ) -> Result<bool> {
        // `CharacterUtils.simpleCaseFold(termAtt.buffer(), 0, termAtt.length())`.
        if !input.increment_token()? {
            return Ok(false);
        }
        // PERF: the default factory's `PackedTokenAttributeImpl` is reached
        // through its concrete type, statically and inlined, as the JIT
        // inlines Java's monomorphic `termAtt` calls (rmp #679
        // devirtualisation); any other implementation takes the `dyn` path.
        let mut att = self.term_att.borrow_impl_mut();
        if let Some(packed) = att.as_any_mut().downcast_mut::<PackedTokenAttributeImpl>() {
            let length = packed.length();
            simple_case_fold(packed.buffer_mut(), 0, length);
            return Ok(true);
        }
        drop(att);
        let mut att = self.term_att.borrow_mut();
        let length = att.length();
        simple_case_fold(att.buffer_mut(), 0, length);
        Ok(true)
    }
}

/// A [`TokenFilter`] that case-folds token terms.
pub type CaseFoldingFilter = TokenFilter<CaseFoldingFilterLogic>;

/// Creates a [`CaseFoldingFilter`] over `input`.
///
/// Equivalent to `CaseFoldingFilter(TokenStream)`, which adds the
/// `CharTermAttribute`.
///
/// # Errors
///
/// What the stream's attribute factory raises for an interface it cannot
/// implement, as Java's `addAttribute` throws.
pub fn new_case_folding_filter(input: Box<dyn TokenStream>) -> Result<CaseFoldingFilter> {
    TokenFilter::with_logic(input, CaseFoldingFilterLogic::new)
}

/// `CaseFoldingFilter` as an owned stage (see [`owned`](crate::analysis::owned)):
/// `if (input.incrementToken()) { CharacterUtils.simpleCaseFold(termAtt.buffer(),
/// 0, termAtt.length()); return true; }`.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct OwnedCaseFoldingFilter;

impl OwnedCaseFoldingFilter {
    /// The filter's work on a token its input produced:
    /// `CharacterUtils.simpleCaseFold(termAtt.buffer(), 0, termAtt.length())`.
    #[inline]
    pub fn fold_case(attrs: &mut crate::analysis::owned::TokenAttrs<'_>) {
        let length = attrs.term.length();
        simple_case_fold(attrs.term.buffer_mut(), 0, length);
    }
}

impl crate::analysis::owned::OwnedTokenFilter for OwnedCaseFoldingFilter {
    #[inline]
    fn increment_token(
        &mut self,
        attrs: &mut crate::analysis::owned::TokenAttrs<'_>,
        input: &mut dyn crate::analysis::owned::OwnedInput,
    ) -> Result<bool> {
        if !input.increment_token(attrs)? {
            return Ok(false);
        }
        Self::fold_case(attrs);
        Ok(true)
    }
}
