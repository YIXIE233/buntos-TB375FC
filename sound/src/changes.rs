// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Finds the changes that matter for the output volume, and for a muted microphone, in the output of `pw-dump --monitor`.
//!
//! The first dump has every object. After that, each change is one more JSON array with the objects that changed.
//! Most of them do not matter: an app that starts to play, the volume of one app, and each client that connects.
//! wpctl and pw-dump are such clients, so a reader that starts them for every change would never stop.
//! So keep only the state that the volume comes from, and report a change only when that state is different.
//! `pw-mon` does not follow metadata, so it does not report a new default device.

use std::collections::HashMap;

use serde_json::{Value, json};

/// The key of the default output device in the `default` metadata of WirePlumber
const DEFAULT_SINK_KEY: &str = "default.audio.sink";
/// The same for the input
const DEFAULT_SOURCE_KEY: &str = "default.audio.source";

#[derive(Default)]
pub struct Changes {
    /// The bytes of the array that is not complete yet
    dump: Vec<u8>,
    /// The first dump came in
    started: bool,
    /// Object id → the part of the object that the result depends on
    seen: HashMap<u64, Value>,
    /// The default devices of the metadata: output, input
    defaults: [Option<Value>; 2],
}

impl Changes {
    /// Takes the next bytes. True if the volume, the mute state or the default device of the outputs may be
    /// different now, or the mute state or the default device of the inputs. Not the volume of an input: browsers change
    /// it all the time in a call. The first complete dump is always a change
    pub fn feed(&mut self, bytes: &[u8]) -> bool {
        let mut changed = false;
        for line in bytes.split_inclusive(|byte| *byte == b'\n') {
            self.dump.extend_from_slice(line);
            // Only the outer array ends at the start of a line
            if self.dump.ends_with(b"\n]\n") {
                let dump = std::mem::take(&mut self.dump);
                changed |= self.read(&dump);
            }
        }
        changed
    }

    fn read(&mut self, dump: &[u8]) -> bool {
        let first = !std::mem::replace(&mut self.started, true);
        // An app can give a name that is not UTF-8. A dump that cannot be read is not a change: if it were, the
        // clients of the reader could cause the next one
        let dump = serde_json::from_str(&String::from_utf8_lossy(dump)).unwrap_or(Value::Null);
        let objects = dump.as_array().map(Vec::as_slice).unwrap_or_default();
        objects
            .iter()
            .fold(first, |changed, object| self.update(object) || changed)
    }

    fn update(&mut self, object: &Value) -> bool {
        let Some(id) = object["id"].as_u64() else {
            return false;
        };
        let state = match object["type"].as_str() {
            Some("PipeWire:Interface:Node") => node_state(&object["info"]),
            Some("PipeWire:Interface:Device") => card_state(&object["info"]),
            Some("PipeWire:Interface:Metadata") => {
                if object["props"]["metadata.name"] != "default" {
                    return false;
                }
                let entries = object["metadata"].as_array();
                // Only new values are in the list. It is empty when a value was deleted, and does not say which one
                if entries.is_none_or(Vec::is_empty) {
                    return true;
                }
                let mut changed = false;
                for entry in entries.into_iter().flatten() {
                    for (key, default) in [DEFAULT_SINK_KEY, DEFAULT_SOURCE_KEY]
                        .into_iter()
                        .zip(&mut self.defaults)
                    {
                        if entry["key"] == key && default.as_ref() != Some(&entry["value"]) {
                            *default = Some(entry["value"].clone());
                            changed = true;
                        }
                    }
                }
                return changed;
            }
            Some(_) => None,
            // An object that is gone has only an id
            None => return self.seen.remove(&id).is_some(),
        };
        let Some(state) = state else {
            return false;
        };
        self.seen.get(&id) != Some(&state) && {
            self.seen.insert(id, state);
            true
        }
    }
}

/// The volume of an output device, or whether an input device is muted. None for other nodes (the streams of apps)
fn node_state(info: &Value) -> Option<Value> {
    let class = info["props"]["media.class"].as_str()?;
    let part = if class.starts_with("Audio/Sink") || class == "Audio/Duplex" {
        volume
    } else if class.starts_with("Audio/Source") {
        mute
    } else {
        return None;
    };
    Some(
        info["params"]["Props"]
            .as_array()
            .into_iter()
            .flatten()
            .map(part)
            .collect(),
    )
}

/// The volumes of the output routes of a sound card, and whether the input routes are muted. None for other devices (cameras)
fn card_state(info: &Value) -> Option<Value> {
    (info["props"]["media.class"] == "Audio/Device").then(|| {
        info["params"]["Route"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|route| {
                let part = if route["direction"] == "Input" {
                    mute
                } else {
                    volume
                };
                json!([route["index"], route["device"], part(&route["props"])])
            })
            .collect()
    })
}

fn mute(props: &Value) -> Value {
    props["mute"].clone()
}

fn volume(props: &Value) -> Value {
    json!([props["mute"], props["channelVolumes"]])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape of PipeWire 1.6 (shortened): a sink, a stream of an app, a card and the default metadata
    const FIRST: &str = r#"[
  {
    "id": 39,
    "type": "PipeWire:Interface:Metadata",
    "props": { "metadata.name": "default" },
    "metadata": [
      { "subject": 0, "key": "default.audio.sink", "type": "Spa:String:JSON", "value": { "name": "a" } }
    ]
  },
  {
    "id": 43,
    "type": "PipeWire:Interface:Node",
    "info": {
      "state": "suspended",
      "props": { "media.class": "Audio/Sink" },
      "params": { "Props": [ { "mute": false, "channelVolumes": [ 1.0, 1.0 ] }, { "params": [ ] } ] }
    }
  }
]
"#;

    fn started() -> Changes {
        let mut changes = Changes::default();
        assert!(changes.feed(FIRST.as_bytes()));
        changes
    }

    /// pw-dump puts every object on its own lines and the brackets of the array at the start of a line
    fn feed(changes: &mut Changes, object: Value) -> bool {
        changes.feed(format!("[\n  {object}\n]\n").as_bytes())
    }

    fn node(id: u32, class: &str, state: &str, mute: bool, volume: f64) -> Value {
        json!({ "id": id, "type": "PipeWire:Interface:Node", "info": {
            "state": state,
            "props": { "media.class": class },
            "params": { "Props": [ { "mute": mute, "channelVolumes": [volume, volume] }, { "params": [] } ] }
        } })
    }

    fn metadata(name: &str, entries: Value) -> Value {
        json!({ "id": 39, "type": "PipeWire:Interface:Metadata",
            "props": { "metadata.name": name }, "metadata": entries })
    }

    #[test]
    fn dumps_are_put_together_from_pieces() {
        let mut changes = Changes::default();
        let (last, rest) = FIRST.as_bytes().split_last().unwrap();
        for byte in rest {
            assert!(!changes.feed(&[*byte]));
        }
        assert!(changes.feed(&[*last]));
        // The same state again is not a change
        assert!(!changes.feed(FIRST.as_bytes()));
        // Two dumps in one piece
        let twice = format!(
            "{FIRST}[\n  {}\n]\n",
            node(43, "Audio/Sink", "idle", true, 1.0)
        );
        assert!(changes.feed(twice.as_bytes()));
    }

    #[test]
    fn an_empty_or_unreadable_first_dump_counts_but_later_ones_do_not() {
        let mut changes = Changes::default();
        assert!(changes.feed(b"[\n  oops\n]\n"));
        assert!(!changes.feed(b"[\n  oops\n]\n"));
        assert!(!changes.feed(b"[\n]\n"));
    }

    #[test]
    fn clients_and_streams_are_not_changes() {
        let mut changes = started();
        // What each wpctl and pw-dump leaves behind
        let client = json!({ "id": 55, "type": "PipeWire:Interface:Client",
            "info": { "props": { "application.name": "wpctl" } } });
        assert!(!feed(&mut changes, client));
        assert!(!feed(&mut changes, json!({ "id": 55, "info": null })));
        // An app starts to play, changes its own volume, and the sink wakes up for it
        for (state, volume) in [("idle", 1.0), ("running", 1.0), ("running", 0.5)] {
            let stream = node(56, "Stream/Output/Audio", state, false, volume);
            assert!(!feed(&mut changes, stream));
            assert!(!feed(
                &mut changes,
                node(43, "Audio/Sink", state, false, 1.0)
            ));
        }
    }

    #[test]
    fn a_muted_microphone_is_a_change_but_not_its_volume() {
        let mut changes = started();
        let mic = |mute, volume| node(57, "Audio/Source", "running", mute, volume);
        assert!(feed(&mut changes, mic(false, 1.0)));
        assert!(!feed(&mut changes, mic(false, 0.1)));
        assert!(feed(&mut changes, mic(true, 0.1)));
        assert!(feed(&mut changes, mic(false, 0.1)));
    }

    #[test]
    fn sinks_are_changes() {
        let mut changes = started();
        assert!(feed(
            &mut changes,
            node(43, "Audio/Sink", "idle", false, 0.5)
        ));
        assert!(feed(
            &mut changes,
            node(43, "Audio/Sink", "idle", true, 0.5)
        ));
        assert!(!feed(
            &mut changes,
            node(43, "Audio/Sink", "idle", true, 0.5)
        ));
        assert!(feed(
            &mut changes,
            node(60, "Audio/Sink", "idle", false, 1.0)
        ));
        assert!(feed(&mut changes, json!({ "id": 60, "info": null })));
        assert!(!feed(&mut changes, json!({ "id": 60, "info": null })));
    }

    #[test]
    fn only_the_default_devices_of_the_metadata_are_a_change() {
        let mut changes = started();
        let entry = |key: &str, name: &str| json!([{ "subject": 0, "key": key, "value": { "name": name } }]);
        let sink = metadata("default", entry("default.audio.sink", "b"));
        assert!(feed(&mut changes, sink.clone()));
        assert!(!feed(&mut changes, sink));
        let source = metadata("default", entry("default.audio.source", "mic"));
        assert!(feed(&mut changes, source.clone()));
        assert!(!feed(&mut changes, source));
        // The input did not replace the output
        assert!(!feed(
            &mut changes,
            metadata("default", entry("default.audio.sink", "b"))
        ));
        assert!(!feed(
            &mut changes,
            metadata("settings", entry("default.audio.sink", "c"))
        ));
        // A deleted value
        assert!(feed(&mut changes, metadata("default", json!([]))));
    }

    #[test]
    fn routes_of_a_card_are_changes() {
        let card = |output: f64, input: f64, muted: bool| {
            json!({ "id": 45, "type": "PipeWire:Interface:Device", "info": {
                "props": { "media.class": "Audio/Device" },
                "params": { "Route": [
                    { "index": 1, "direction": "Input", "device": 3,
                      "props": { "mute": muted, "channelVolumes": [input] } },
                    { "index": 4, "direction": "Output", "device": 4,
                      "props": { "mute": false, "channelVolumes": [output] } }
                ] }
            } })
        };
        let mut changes = started();
        assert!(feed(&mut changes, card(1.0, 1.0, false)));
        assert!(!feed(&mut changes, card(1.0, 0.2, false)));
        assert!(feed(&mut changes, card(0.5, 0.2, false)));
        assert!(feed(&mut changes, card(0.5, 0.2, true)));
    }
}
