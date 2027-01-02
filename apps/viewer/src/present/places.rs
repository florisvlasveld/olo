//! Which display the slides go on, and which the speaker's view.

use olo_kit::WindowCx;
use olo_protocol::{Client, OutputConfig, OutputInfo, Reply, Request};

/// A display of the desktop's.
#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    /// Its connector ("HDMI-A-1").
    pub name: String,
    /// What people call it.
    pub label: String,
    pub built_in: bool,
}

/// A display showing the same picture as another.
#[derive(Debug, Clone, PartialEq)]
pub struct Mirror {
    pub name: String,
    /// The one of the two the room sees, by what people call it.
    pub label: String,
    /// Where the settings of the one it mirrors are kept
    /// (`OutputInfo::key`), which is what turns mirroring on again.
    pub of: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Displays {
    pub shown: Vec<Display>,
    pub mirrors: Vec<Mirror>,
    /// The one the document's window is on.
    pub here: Option<String>,
}

/// Where a talk's windows go. No presenter: one display, the slides on it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Places {
    pub slides: Option<String>,
    pub presenter: Option<String>,
}

/// The display the window is on, by its connector.
pub fn display_of(cx: &WindowCx) -> Option<String> {
    let here = cx.display_bounds()?;
    olo_kit::displays().into_iter().zip(olo_kit::display_names()).find(|(b, _)| *b == here)?.1
}

fn built_in(name: &str) -> bool {
    name.starts_with("eDP") || name.starts_with("LVDS")
}

impl Displays {
    /// Asks the desktop (on a worker: it may take a moment to answer).
    pub fn read(here: Option<String>) -> Displays {
        let outputs = match Client::connect().map_err(|e| e.to_string()).and_then(|mut c| c.request(&Request::Outputs).map_err(|e| e.to_string())) {
            Ok(Reply::Outputs { outputs }) => outputs,
            Ok(_) => Vec::new(),
            Err(e) => {
                tracing::warn!("the displays couldn't be asked for: {e}");
                Vec::new()
            }
        };
        Self::of(&outputs, here)
    }

    fn of(outputs: &[OutputInfo], here: Option<String>) -> Displays {
        let shown = outputs.iter().filter(|o| o.in_desktop()).map(|o| Display { name: o.name.clone(), label: olo_kit::words::of(o.display_name()).to_string(), built_in: built_in(&o.name) }).collect();
        let mirrors = outputs
            .iter()
            .filter(|o| !o.off)
            .filter_map(|o| {
                let of = outputs.iter().find(|m| Some(&m.name) == o.mirror_of.as_ref())?;
                let outside = if built_in(&o.name) { of } else { o };
                Some(Mirror { name: o.name.clone(), label: olo_kit::words::of(outside.display_name()).to_string(), of: of.key.clone() })
            })
            .collect();
        // (A window that is on none yet opens on the main one, mostly.)
        let here = here.or_else(|| outputs.iter().find(|o| o.main).map(|o| o.name.clone()));
        Displays { shown, mirrors, here }
    }

    /// What a list of them calls `display`: two of one model are told
    /// apart by where they are plugged in. (Not in its `label`, which says
    /// whether a display has been here before.)
    pub fn listed(&self, display: &Display) -> String {
        let alike = self.shown.iter().filter(|d| d.label == display.label).count() > 1;
        if alike { format!("{} ({})", display.label, display.name) } else { display.label.clone() }
    }

    /// The display called `name`: its connector, or what people call it.
    fn named(&self, name: &str) -> Option<&Display> {
        self.shown.iter().find(|d| d.name == name).or_else(|| self.shown.iter().find(|d| d.label.eq_ignore_ascii_case(name)))
    }

    /// The slides go on the display chosen (`on`), else on one outside
    /// the computer, else on one the document's window isn't on. The
    /// speaker's view goes on the built-in display, else on the one the
    /// document's window is on.
    pub fn places(&self, on: Option<&str>, swapped: bool) -> Places {
        let first = |fits: &dyn Fn(&Display) -> bool| self.shown.iter().find(|d| fits(d));
        let here = |d: &Display| self.here.as_deref() == Some(d.name.as_str());
        let Some(slides) = on.and_then(|name| self.named(name)).or_else(|| if first(&|d| d.built_in).is_some() { first(&|d| !d.built_in) } else { first(&|d| !here(d)) }).or(self.shown.first()) else {
            return Places::default();
        };
        let other = |fits: &dyn Fn(&Display) -> bool| first(&|d| d.name != slides.name && fits(d));
        let presenter = other(&|d| d.built_in).or_else(|| other(&here)).or_else(|| other(&|_| true));
        let (slides, presenter) = (Some(slides.name.clone()), presenter.map(|d| d.name.clone()));
        match presenter {
            Some(_) if swapped => Places { slides: presenter, presenter: slides },
            _ => Places { slides, presenter },
        }
    }
}

/// Has the display `name` mirror the one whose settings are kept under
/// `of`, or stand alone for an empty `of`.
pub fn mirror(name: &str, of: &str) {
    let config = OutputConfig { mirror: Some(of.to_owned()), ..Default::default() };
    let asked = Client::connect().map_err(|e| e.to_string()).and_then(|mut c| c.request(&Request::ConfigureOutput { name: name.to_owned(), config, mode_preview: None }).map_err(|e| e.to_string()));
    if let Err(e) = asked {
        tracing::warn!("{name} couldn't be mirrored or taken out of mirroring: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn displays(names: &[&str], here: &str) -> Displays {
        Displays { shown: names.iter().map(|n| Display { name: (*n).into(), label: format!("The {n}"), built_in: built_in(n) }).collect(), mirrors: Vec::new(), here: Some(here.into()) }
    }

    /// The notes must never come up on the display the room sees.
    #[test]
    fn the_notes_stay_with_the_speaker() {
        let places = |d: &Displays, on: Option<&str>, swapped| {
            let p = d.places(on, swapped);
            (p.slides.unwrap_or_default(), p.presenter.unwrap_or_default())
        };
        let at = |slides: &str, presenter: &str| (slides.to_owned(), presenter.to_owned());
        // A laptop and a projector, whichever the document is on.
        for here in ["eDP-1", "HDMI-A-1"] {
            assert_eq!(places(&displays(&["eDP-1", "HDMI-A-1"], here), None, false), at("HDMI-A-1", "eDP-1"));
        }
        // Two monitors and no built-in display.
        assert_eq!(places(&displays(&["DP-1", "DP-2"], "DP-2"), None, false), at("DP-1", "DP-2"));
        // Chosen by what people call it, and swapped.
        let desk = displays(&["eDP-1", "DP-1", "HDMI-A-1"], "DP-1");
        assert_eq!(places(&desk, Some("the hdmi-a-1"), false), at("HDMI-A-1", "eDP-1"));
        assert_eq!(places(&desk, Some("HDMI-A-1"), true), at("eDP-1", "HDMI-A-1"));
        // The lid closed on the notes, or the display chosen gone: slides
        // alone on what is left.
        assert_eq!(places(&displays(&["HDMI-A-1"], "eDP-1"), None, true), at("HDMI-A-1", ""));
        assert_eq!(places(&displays(&["eDP-1"], "eDP-1"), Some("HDMI-A-1"), false), at("eDP-1", ""));
    }
}
