//! Error accumulation: macros report every problem they find at once, each
//! spanned on the offending Rust tokens.

use proc_macro2::{Span, TokenStream};
use quote::ToTokens;

/// A list of spanned compile errors.
#[derive(Default)]
pub(crate) struct Errors(Option<syn::Error>);

impl Errors {
    /// Add an error.
    pub(crate) fn push(&mut self, error: syn::Error) {
        match &mut self.0 {
            Some(e) => e.combine(error),
            None => self.0 = Some(error),
        }
    }

    /// Add an error at `span`.
    pub(crate) fn at(&mut self, span: Span, message: impl std::fmt::Display) {
        self.push(syn::Error::new(span, message));
    }

    /// Add an error spanning `tokens`.
    pub(crate) fn spanned(&mut self, tokens: impl ToTokens, message: impl std::fmt::Display) {
        self.push(syn::Error::new_spanned(tokens, message));
    }

    /// Record the error of `result`, returning its value.
    pub(crate) fn take<T>(&mut self, result: syn::Result<T>) -> Option<T> {
        match result {
            Ok(v) => Some(v),
            Err(e) => {
                self.push(e);
                None
            }
        }
    }

    /// Whether no error was recorded.
    pub(crate) const fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// `Ok(())` without errors, or all of them.
    pub(crate) fn finish(self) -> syn::Result<()> {
        self.0.map_or(Ok(()), Err)
    }

    /// The errors as `compile_error!` invocations (empty without errors).
    pub(crate) fn to_compile_errors(&self) -> TokenStream {
        self.0
            .as_ref()
            .map(syn::Error::to_compile_error)
            .unwrap_or_default()
    }

    /// Append `compile_error!` invocations directly into `out`, doing nothing
    /// (and allocating nothing) when there are no errors.
    pub(crate) fn emit(&self, out: &mut TokenStream) {
        if let Some(e) = &self.0 {
            out.extend(e.to_compile_error());
        }
    }
}
