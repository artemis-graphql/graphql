# artemis-code-first-macros

Proc-macro crate for `artemis-code-first`: `#[object]`,
`#[derive(SimpleObject)]`, `#[derive(InputObject)]`, `#[derive(Enum)]`,
`#[derive(Union)]`, `#[derive(Interface)]`, and `#[derive(Scalar)]`.

This is a lockstep implementation detail of `artemis-code-first`; depend
on `artemis-code-first` directly (which re-exports all macros under its
default `macros` feature).
