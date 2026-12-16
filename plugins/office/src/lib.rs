//! Optional Office (`.xlsx`, `.docx`, and `.pptx`) application plugin for `axp-cu`.
//!
//! Implements [`axp_cu_core::CuPlugin`] to provide `office_inspect_sheet`,
//! `office_edit_cells`, `office_inspect_doc`, `office_edit_doc`,
//! `office_inspect_slides`, and `office_edit_slides`
//! capabilities on top of a [`axp_cu_core::ShellExecutor`].

pub mod docx;
pub mod plugin;
pub mod pptx;
pub mod xlsx;

pub use docx::{DocEdit, edit_doc, inspect_doc, parse_doc_edits};
pub use plugin::OfficePlugin;
pub use pptx::{SlideEdit, SlideTarget, edit_slides, inspect_slides, parse_slide_edits};
pub use xlsx::{CellEdit, edit_cells, inspect_sheet, parse_cell_edits, validate_cell_ref};
