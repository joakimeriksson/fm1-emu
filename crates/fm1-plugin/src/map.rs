//! A MIDI controller as the panel in the plugin (crates/fm1-map): the host's MIDI goes through
//! the chosen profile on the machine's thread, at the frame it is due, to the panel's keys,
//! buttons and encoders or to the MIDI IN jack. The window picks the profile, learns bindings,
//! shows them over the panel; a control bound to Record starts the recorder.

use fm1_map::{KeysMode, Profile, Target};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The project's controller: the profile chosen (with what was learned in it), or none.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Controller {
    /// false: never chosen in this project, so the last choice in any project is used
    #[serde(default)]
    pub chosen: bool,
    #[serde(default)]
    pub profile: Option<Profile>,
}

impl Controller {
    /// What a project saved before controller profiles has: none, as chosen.
    pub fn before_profiles() -> Controller {
        Controller { chosen: true, profile: None }
    }
    /// As nih-plug keeps a persisted field: JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// What the machine's thread tells the window about the controller.
pub struct MapView {
    pub profile: Option<Profile>,
    /// counts changes of the profile (learned, unbound, another chosen)
    pub rev: u64,
    pub keys_mode: KeysMode,
    pub learning: Option<Target>,
    /// keys and buttons the controller holds
    pub down: [bool; 41],
    /// encoder clicks the controller turned, all told, by panel::ENCS index
    pub enc: [i32; 7],
    /// a learned profile for the window to save to the user's profiles (off the machine's
    /// thread, which fills the audio)
    pub save: Option<Profile>,
    /// counts the controller's "labels" presses
    pub labels: u32,
    /// a line for the status bar
    pub msg: Option<String>,
}

impl Default for MapView {
    fn default() -> Self {
        MapView {
            profile: None,
            rev: 0,
            keys_mode: KeysMode::Panel,
            learning: None,
            down: [false; 41],
            enc: [0; 7],
            save: None,
            labels: 0,
            msg: None,
        }
    }
}

/// The file that remembers the last controller chosen, for new projects.
fn last_file() -> Option<PathBuf> {
    fm1_map::user_dir().and_then(|d| d.parent().map(|p| p.join("plugin-controller.txt")))
}

/// The profile the last project chose ("" for none), if one did.
pub fn last_choice() -> Option<Option<Profile>> {
    let name = std::fs::read_to_string(last_file()?).ok()?;
    let name = name.trim();
    if name.is_empty() {
        return Some(None);
    }
    let (all, _) = fm1_map::all_profiles();
    all.into_iter().find(|p| p.name == name).map(Some)
}

pub fn remember(p: Option<&Profile>) {
    if let Some(f) = last_file() {
        if let Some(d) = f.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(f, p.map_or("", |p| p.name.as_str()));
    }
}

/// The target of a panel hit (the editor's codes: 0..6 an encoder, 7 MASTER, 100 + id a button
/// or a key); a key learns the key zone so the note pressed plays it.
pub fn target_of_hit(code: i32) -> Option<Target> {
    match code {
        0..=6 => Some(Target::Enc(crate::panel::ENCS[code as usize].1)),
        7 => None, // MASTER: the host's Master parameter (see engine.rs)
        100..=113 => Some(Target::Button((code - 100) as u8)),
        114..=140 => Some(Target::Key((code - 114) as u8)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Fm1;
    use nih_plug::prelude::{Plugin, PluginState};

    /// The window's theme is in the state: saved and read back with the other fields. A state
    /// saved before the Theme menu has none, and loading it changes nothing: a new instance stays
    /// grey, one with another theme showing keeps it. A name no build knows draws grey.
    #[test]
    fn the_theme_is_in_the_state_and_a_state_without_one_leaves_it_as_it_is() {
        use nih_plug::prelude::Params;
        use crate::panel::{Theme, THEMES};
        let p = crate::Fm1Params::default();
        assert_eq!(*p.theme.lock().unwrap(), THEMES[0].0);
        *p.theme.lock().unwrap() = THEMES[3].0.to_string();
        let saved = p.serialize_fields();
        let q = crate::Fm1Params::default();
        q.deserialize_fields(&saved);
        assert_eq!(*q.theme.lock().unwrap(), THEMES[3].0);
        let mut before = saved.clone();
        assert!(before.remove("theme").is_some());
        let old = crate::Fm1Params::default();
        old.deserialize_fields(&before);
        assert_eq!(*old.theme.lock().unwrap(), THEMES[0].0);
        // (into an instance that shows another: as the host's state call does, through filter_state)
        let showing = crate::Fm1Params::default();
        *showing.theme.lock().unwrap() = THEMES[3].0.to_string();
        let mut state = PluginState { version: "0.5.1".into(), params: Default::default(), fields: before.clone() };
        Fm1::filter_state(&mut state);
        assert!(!state.fields.contains_key("theme"));
        showing.deserialize_fields(&state.fields);
        assert_eq!(*showing.theme.lock().unwrap(), THEMES[3].0);
        // (what the window draws for a name: its theme, and grey for one this build does not know)
        assert_eq!(Theme::by_name(THEMES[3].0).body_top, THEMES[3].2.body_top);
        assert_ne!(THEMES[3].2.body_top, THEMES[0].2.body_top);
        assert_eq!(Theme::by_name("a theme of a later build").body_top, THEMES[0].2.body_top);
    }

    #[test]
    fn an_old_project_gets_no_profile_and_a_new_one_keeps_its_own() {
        // a state saved before profiles: no "controller"
        let mut old = PluginState { version: "0.4.0".into(), params: Default::default(), fields: Default::default() };
        old.fields.insert("firmware".into(), "{}".into());
        Fm1::filter_state(&mut old);
        let c: Controller = serde_json::from_str(&old.fields["controller"]).unwrap();
        assert!(c.chosen && c.profile.is_none());
        // a state saved with one keeps it
        let mine = Controller { chosen: true, profile: Some(Profile { name: "Mine".into(), ..Profile::default() }) };
        let mut new = PluginState { version: "0.5.0".into(), params: Default::default(), fields: Default::default() };
        new.fields.insert("controller".into(), mine.to_json());
        Fm1::filter_state(&mut new);
        let c: Controller = serde_json::from_str(&new.fields["controller"]).unwrap();
        assert_eq!(c.profile.map(|p| p.name).as_deref(), Some("Mine"));
    }
}
