//! Measurement commands (phases 1-3 of DESIGN-NEXT.md). They read the real inputs, print a report and
//! write CSVs to `out/`. None of them is needed to publish or install; they are how the design numbers
//! were produced. Most use [`manifest::resolve`], a measurement model of what each version contains.
pub mod compliance;
pub mod editiondiff;
pub mod exe;
pub mod exeleak;
pub mod faf_scan;
pub mod finalcheck;
pub mod hiding;
pub mod keyframes;
pub mod manifest;
pub mod mountcheck;
pub mod simulate;
