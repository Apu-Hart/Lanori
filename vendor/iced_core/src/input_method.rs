//! Composition events from the platform input method.

use crate::{Rectangle, widget};
use std::ops::Range;

/// An event produced by the system input method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The system started composition.
    Opened,
    /// The uncommitted text and optional UTF-8 selection byte range.
    Preedit(String, Option<Range<usize>>),
    /// Text committed to the target input.
    Commit(String),
    /// The system ended composition.
    Closed,
}

/// The focused input and its caret in logical window coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    /// Identity of this input for the lifetime of its widget state.
    pub target: widget::Id,
    /// Rectangle the candidate window should leave unobstructed.
    pub caret: Rectangle,
}
