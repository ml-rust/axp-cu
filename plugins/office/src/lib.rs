//! Optional Office (`.xlsx`) application plugin for `axp-cu`.
//!
//! Implements [`axp_cu_core::CuPlugin`] to provide `office_inspect_sheet` and
//! `office_edit_cells` capabilities on top of a [`axp_cu_core::ShellExecutor`].

pub mod xlsx;

pub use xlsx::{
    CellEdit, OfficePlugin, edit_cells, inspect_sheet, parse_cell_edits, validate_cell_ref,
};
