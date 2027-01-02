//! Olo's Interface Kit.
#![allow(clippy::type_complexity)]
#![allow(clippy::collapsible_else_if)]
#![allow(missing_docs)]
#![allow(unused_mut)] // (False positives in the Wayland client.)

pub mod agent;
mod app;
mod asset_cache;
mod assets;
mod bounds_tree;
pub mod clipboard;
#[cfg(test)]
mod clock_tests;
mod color;
#[cfg(test)]
mod detached_tests;
mod dispatch;
mod display;
pub use display::refuse_headless_window;
pub mod dropped;
mod elastic;
mod element;
mod executor;
#[cfg(test)]
mod flush_tests;
mod geometry;
#[cfg(test)]
mod hover_tests;
mod interactive;
mod layout;
#[cfg(test)]
mod offscreen_tests;
mod outline;
#[cfg(test)]
mod pace_tests;
mod painter;
mod path_builder;
mod platform;
mod raise;
#[cfg(test)]
mod raised_tests;
pub use raise::{RaiseGroup, RaisePlace};
mod scene;
#[cfg(test)]
mod scene_bench;
mod scroll;
mod session_end;
pub use session_end::{SessionEnd, SessionEndAnswer, SessionEndEvent, SessionEnding, session_ended};
mod shared_string;
mod shared_uri;
#[cfg(test)]
mod shown_tests;
mod sight;
#[cfg(test)]
mod sight_tests;
mod stage;
pub use stage::WindowState;
mod arc_cow;
mod refineable;
mod stats;
mod style;
mod styled;
mod svg_renderer;
#[cfg(test)]
mod tag_tests;
mod text_system;
mod tree;
mod util;
mod view;
mod window;
use olo_yuv as yuv;

pub use anyhow::Result;
pub use app::*;
pub use arc_cow::ArcCow;
pub use asset_cache::*;
pub use assets::*;
pub use color::*;
pub use elastic::*;
pub use element::{
    AnyElement, ControlState, Element, ElementId, InteractiveElement, IntoElement, ParentElement, TextInputEvent, TextLink, TextPurpose, canvas, control_canvas, div, row_tops, sized_rows,
    styled_text, uniform_rows, view_canvas,
};
pub(crate) use executor::*;
pub use geometry::*;
pub use interactive::*;
pub use layout::AvailableSpace;
pub use painter::*;
pub use path_builder::*;
pub use platform::*;
pub use refineable::*;
pub use scene::*;
pub use scroll::{FocusHandle, ScrollHandle};
pub use shared_string::*;
pub use shared_uri::*;
pub use sight::{SightEnd, SightEvent, SightWatch};
pub use stats::FrameStats;
pub use style::*;
pub use styled::*;
pub(crate) use svg_renderer::*;
pub use text_system::*;
pub use tree::{DISABLED_OPACITY, Measuring};
pub use util::FluentBuilder;
pub use view::{AnyChild, Child, Cx, Doer, Invalidator, TextInput, View, ViewRef};
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub use window::set_standalone_text;
pub use window::{ControlColors, LocalWindow, NodeRef, WindowCx, control_colors, holds_until, scale_factor, thread_text_system, viewport_size, with_window_on};
pub use yuv::{YuvFrame, YuvMatrix, YuvMemory};

pub use olo_app as app_kit;
pub use olo_app::{Looper, LooperHandle, Messenger, Task, TimerId, pool};
