//! "Render" tab: mixes a replay (loaded from a file, or recorded in-game) with the
//! loaded clickpack into a .wav file, like the Render tab of non-live ZCB.

use super::*;

const RECORD_FPS: f64 = 240.0;
const MAX_RENDER_SECONDS: f64 = 60.0 * 60.0;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Default)]
pub enum Postprocess {
    #[default]
    None,
    Normalize,
    Clamp,
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct RenderSettings {
    pub sample_rate: u32,
    pub noise: bool,
    pub noise_volume: f64,
    pub sort_actions: bool,
    pub discard_deaths: bool,
    pub swap_players: bool,
    pub reverse: bool,
    pub override_fps: bool,
    pub fps: f64,
    pub postprocess: Postprocess,
}

impl Default for RenderSettings {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            noise: false,
            noise_volume: 1.0,
            sort_actions: true,
            discard_deaths: true,
            swap_players: false,
            reverse: false,
            override_fps: false,
            fps: RECORD_FPS,
            postprocess: Postprocess::None,
        }
    }
}

#[derive(Clone, Copy)]
struct Action {
    time: f64,
    button: Button,
    player2: bool,
    down: bool,
}

#[derive(Clone, Default)]
pub struct Replay {
    fps: f64,
    actions: Vec<Action>,
    name: String,
}

#[derive(Default)]
pub struct RenderState {
    replay: Replay,
    recording: Vec<Action>,
    record: bool,
    /// filled by the file dialog thread
    picked: Arc<Mutex<Option<Result<Replay, String>>>>,
}

fn number(v: &serde_json::Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|x| x.as_f64())
}

fn flag(v: &serde_json::Value, key: &str) -> bool {
    v.get(key)
        .map(|x| x.as_bool().unwrap_or_else(|| x.as_i64() == Some(1)))
        .unwrap_or(false)
}

/// Supports GDR (.gdr msgpack, .gdr.json) and Mega Hack Replay (.mhr.json)
fn parse_replay(data: &[u8], name: String) -> Result<Replay, String> {
    let root: serde_json::Value = serde_json::from_slice(data)
        .ok()
        .or_else(|| rmp_serde::from_slice(data).ok())
        .ok_or("not a GDR or MHR replay")?;

    let (fps, list, is_mhr) = if let Some(list) = root.get("inputs").and_then(|x| x.as_array()) {
        (number(&root, "framerate").unwrap_or(RECORD_FPS), list, false)
    } else if let Some(list) = root.get("events").and_then(|x| x.as_array()) {
        let fps = root.get("meta").and_then(|m| number(m, "fps"));
        (fps.ok_or("MHR replay has no FPS")?, list, true)
    } else {
        return Err("replay has no inputs".into());
    };
    if !(fps.is_finite() && fps > 0.0) {
        return Err("replay has an invalid FPS".into());
    }

    let mut actions = Vec::with_capacity(list.len());
    for input in list {
        let Some(frame) = number(input, "frame") else {
            continue;
        };
        // MHR also stores physics-only events without a "down" key
        if input.get("down").is_none() {
            continue;
        }
        let button = match number(input, "btn").unwrap_or(1.0) as i64 {
            2 => Button::Left,
            3 => Button::Right,
            _ => Button::Jump,
        };
        actions.push(Action {
            time: frame / fps,
            button,
            player2: flag(input, if is_mhr { "p2" } else { "2p" }),
            down: flag(input, "down"),
        });
    }
    if actions.is_empty() {
        return Err("replay has no inputs".into());
    }
    Ok(Replay { fps, actions, name })
}

fn prepare_actions(replay: &Replay, s: &RenderSettings) -> Vec<Action> {
    let scale = if s.override_fps && s.fps > 0.0 {
        replay.fps / s.fps
    } else {
        1.0
    };
    let mut actions: Vec<Action> = Vec::with_capacity(replay.actions.len());
    for a in &replay.actions {
        let mut a = *a;
        a.time *= scale;
        a.player2 ^= s.swap_players;
        // time going backwards means the player died and restarted from there
        if s.discard_deaths {
            while actions.last().is_some_and(|last| last.time > a.time) {
                actions.pop();
            }
        }
        actions.push(a);
    }
    if s.sort_actions {
        actions.sort_by(|a, b| a.time.total_cmp(&b.time));
    }
    actions
}

/// adds `sound` into `out` starting at `start`, stopping at `end`
fn mix(
    out: &mut Vec<[f32; 2]>,
    sound: &kittyaudio::Sound,
    start: usize,
    end: usize,
    pitch: f64,
    volume: f32,
    rate: u32,
) {
    let frames = &sound.frames;
    let step = pitch * sound.sample_rate() as f64 / rate as f64;
    if frames.is_empty() || !(step > 0.0) {
        return;
    }
    let len = ((frames.len() as f64 / step).ceil() as usize).min(end.saturating_sub(start));
    if out.len() < start + len {
        out.resize(start + len, [0.0; 2]);
    }
    for i in 0..len {
        let pos = i as f64 * step;
        let idx = pos as usize;
        if idx >= frames.len() {
            break;
        }
        let t = (pos - idx as f64) as f32;
        let a = &frames[idx];
        let b = &frames[(idx + 1).min(frames.len() - 1)];
        out[start + i][0] += (a.left + (b.left - a.left) * t) * volume;
        out[start + i][1] += (a.right + (b.right - a.right) * t) * volume;
    }
}

fn write_wav(path: &Path, samples: &[[f32; 2]], rate: u32) -> std::io::Result<()> {
    use std::io::Write;
    let data_len = u32::try_from(samples.len() * 8)
        .map_err(|_| std::io::Error::other("render is too long for a .wav file"))?;
    let mut w = std::io::BufWriter::new(std::fs::File::create(path)?);
    w.write_all(b"RIFF")?;
    w.write_all(&(36 + data_len).to_le_bytes())?;
    w.write_all(b"WAVEfmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&3u16.to_le_bytes())?; // IEEE float
    w.write_all(&2u16.to_le_bytes())?; // stereo
    w.write_all(&rate.to_le_bytes())?;
    w.write_all(&(rate * 8).to_le_bytes())?;
    w.write_all(&8u16.to_le_bytes())?;
    w.write_all(&32u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data_len.to_le_bytes())?;
    for [l, r] in samples {
        w.write_all(&l.to_le_bytes())?;
        w.write_all(&r.to_le_bytes())?;
    }
    w.flush()
}

fn save_gdr(path: &Path, actions: &[Action]) -> Result<(), String> {
    let inputs: Vec<_> = actions
        .iter()
        .map(|a| {
            serde_json::json!({
                "frame": (a.time * RECORD_FPS).round() as u64,
                "btn": a.button as u8,
                "2p": a.player2,
                "down": a.down,
            })
        })
        .collect();
    let root = serde_json::json!({ "framerate": RECORD_FPS, "inputs": inputs });
    std::fs::write(path, root.to_string()).map_err(|e| e.to_string())
}

impl Bot {
    /// called for every input, even if the clickbot is disabled
    pub(super) fn record_action(&mut self, button: Button, player2: bool, down: bool) {
        if !self.render.record || !self.is_in_level {
            return;
        }
        let time = if self.playlayer_time > 0.0 {
            self.playlayer_time
        } else {
            self.level_start.elapsed().as_secs_f64()
        };
        let rec = &mut self.render.recording;
        // a new attempt or level: start over
        if rec.last().is_some_and(|last| time + 0.5 < last.time) {
            rec.clear();
        }
        rec.push(Action {
            time,
            button,
            player2,
            down,
        });
    }

    pub(super) fn clear_recording(&mut self) {
        if self.render.record {
            self.render.recording.clear();
        }
    }

    fn render_audio(&mut self) -> Result<Vec<[f32; 2]>, String> {
        let s = self.conf.render.clone();
        let rate = s.sample_rate.clamp(8_000, 192_000);
        let actions = prepare_actions(&self.render.replay, &s);
        if actions.last().map_or(true, |a| a.time > MAX_RENDER_SECONDS) {
            return Err("replay is empty or longer than an hour".into());
        }

        // pick every sound first, so that cutting knows where the next one starts
        let mut events = Vec::with_capacity(actions.len());
        let mut prev_times = ClickTimes::default();
        for a in &actions {
            if a.button.is_platformer()
                && !self.conf.force_playing_platformer
                && !self.clickpack.has_platformer_sounds
            {
                continue;
            }
            let prev =
                prev_times.get_prev_time(a.button, a.player2, self.conf.decouple_platformer);
            if prev.typ.is_click() == a.down {
                continue;
            }
            let dt = (a.time - prev.time).abs();
            let typ = ClickType::from_time(a.down, dt, &self.conf.timings);
            if self.conf.ignored_click_types.is_ignored(typ) {
                continue;
            }
            prev_times.set_time(
                a.button,
                a.player2,
                ClickTime { time: a.time, typ },
                self.conf.decouple_platformer,
            );

            let vol = &self.conf.volume_settings;
            let mut volume = 1.0;
            if vol.volume_var != 0.0 {
                volume += utils::f64_range(-vol.volume_var..=vol.volume_var);
            }
            if (a.down || vol.change_releases_volume) && dt < vol.spam_time && vol.enabled {
                let offset = (vol.spam_time - dt) * vol.spam_vol_offset_factor;
                volume -= offset.min(vol.max_spam_vol_offset);
            }
            if a.button.is_platformer() {
                volume *= vol.platformer_volume_factor;
            }
            volume *= vol.global_volume;

            let pitch = self.get_pitch() * self.conf.click_speedhack;
            let click = self.clickpack.get_random_click(typ, a.player2, a.button);
            let start = (a.time.max(0.0) * rate as f64).round() as usize;
            events.push((start, typ, click, pitch, volume as f32));
        }

        let mut out = Vec::new();
        let mut next_cut = usize::MAX;
        // back to front, so `next_cut` is the start of the next cutting sound
        for (start, typ, click, pitch, volume) in events.iter().rev() {
            mix(&mut out, &click.sound, *start, next_cut, *pitch, *volume, rate);
            if self.conf.cut_sounds && (!typ.is_release() || self.conf.cut_by_releases) {
                next_cut = *start;
            }
        }
        if out.is_empty() {
            return Err("nothing to render, check the timings and ignored click types".into());
        }

        // loop the noise file under the whole render
        if let (true, Some(noise)) = (s.noise, self.clickpack.noise.as_ref()) {
            let step = noise.sound.sample_rate() as f64 / rate as f64;
            let len = (noise.sound.frames.len() as f64 / step) as usize;
            let total = out.len();
            for start in (0..total).step_by(len.max(1)) {
                mix(
                    &mut out,
                    &noise.sound,
                    start,
                    total,
                    1.0,
                    s.noise_volume as f32,
                    rate,
                );
            }
        }

        match s.postprocess {
            Postprocess::None => {}
            Postprocess::Normalize => {
                let peak = out.iter().flatten().fold(0.0f32, |p, x| p.max(x.abs()));
                if peak > 0.0 {
                    out.iter_mut().flatten().for_each(|x| *x /= peak);
                }
            }
            Postprocess::Clamp => out
                .iter_mut()
                .flatten()
                .for_each(|x| *x = x.clamp(-1.0, 1.0)),
        }
        if s.reverse {
            out.reverse();
        }
        Ok(out)
    }

    fn open_replay_dialog(&self) {
        let picked = self.render.picked.clone();
        std::thread::spawn(move || {
            let Some(path) = FileDialog::new()
                .add_filter("Replay", &["gdr", "json"])
                .pick_file()
            else {
                return;
            };
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let result = std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|data| parse_replay(&data, name));
            *picked.lock() = Some(result);
        });
    }

    fn render_and_save(&mut self) {
        let start = Instant::now();
        let samples = match self.render_audio() {
            Ok(samples) => samples,
            Err(e) => {
                self.toasts
                    .lock()
                    .add(Toast::error(format!("Render failed: {e}")));
                return;
            }
        };
        let took = start.elapsed();
        let rate = self.conf.render.sample_rate.clamp(8_000, 192_000);
        let toasts = self.toasts.clone();
        std::thread::spawn(move || {
            let Some(path) = FileDialog::new()
                .add_filter("WAV audio", &["wav"])
                .set_file_name("render.wav")
                .save_file()
            else {
                return;
            };
            let toast = match write_wav(&path, &samples, rate) {
                Ok(()) => Toast::success(format!("Rendered in {took:?} and saved")),
                Err(e) => Toast::error(format!("Failed to write WAV: {e}")),
            };
            toasts.lock().add(toast);
        });
    }

    pub(super) fn show_render_window(&mut self, ui: &mut egui::Ui) {
        let picked = self.render.picked.lock().take();
        match picked {
            Some(Ok(replay)) => {
                self.conf.render.fps = replay.fps;
                self.render.replay = replay;
            }
            Some(Err(e)) => {
                self.toasts
                    .lock()
                    .add(Toast::error(format!("Failed to load replay: {e}")));
            }
            None => {}
        }

        ui.heading("Replay");
        if ui.button("Select replay").clicked() {
            self.open_replay_dialog();
        }
        ui.checkbox(&mut self.render.record, "Record my inputs")
            .on_hover_text("Keeps the current attempt. Restarting clears it");
        ui.horizontal(|ui| {
            let count = self.render.recording.len();
            ui.label(format!("{count} recorded"));
            ui.add_enabled_ui(count > 0, |ui| {
                if ui.button("Use recording").clicked() {
                    self.render.replay = Replay {
                        fps: RECORD_FPS,
                        actions: self.render.recording.clone(),
                        name: "recording".to_string(),
                    };
                    self.conf.render.fps = RECORD_FPS;
                }
                if ui.button("Save .gdr.json").clicked() {
                    let actions = self.render.recording.clone();
                    let toasts = self.toasts.clone();
                    std::thread::spawn(move || {
                        let Some(path) = FileDialog::new()
                            .set_file_name("recording.gdr.json")
                            .save_file()
                        else {
                            return;
                        };
                        if let Err(e) = save_gdr(&path, &actions) {
                            toasts
                                .lock()
                                .add(Toast::error(format!("Failed to save: {e}")));
                        }
                    });
                }
            });
        });
        let replay = &self.render.replay;
        if replay.actions.is_empty() {
            ui.label("No replay loaded");
        } else {
            ui.label(format!(
                "{}: {} actions, {} FPS",
                replay.name,
                replay.actions.len(),
                replay.fps
            ));
        }

        ui.separator();
        ui.heading("Render settings");
        ui.label("Timings, volume, pitch and cut sounds come from the Audio tab.");
        let has_noise = self.clickpack.has_noise();
        let s = &mut self.conf.render;
        drag_value(ui, &mut s.sample_rate, "Sample rate", 8_000..=192_000, "");
        ui.horizontal(|ui| {
            ui.checkbox(&mut s.override_fps, "Override FPS");
            ui.add_enabled(
                s.override_fps,
                DragValue::new(&mut s.fps).clamp_range(1.0..=100_000.0),
            );
        });
        ui.add_enabled_ui(has_noise, |ui| {
            ui.checkbox(&mut s.noise, "Overlay noise")
                .on_disabled_hover_text("Your clickpack doesn't have a noise file");
            drag_value(ui, &mut s.noise_volume, "Noise volume", 0.0..=100.0, "");
        });
        ui.checkbox(&mut s.sort_actions, "Sort actions");
        ui.checkbox(&mut s.discard_deaths, "Discard deaths");
        ui.checkbox(&mut s.swap_players, "Swap players");
        ui.checkbox(&mut s.reverse, "Reverse audio");
        ui.horizontal(|ui| {
            ui.radio_value(&mut s.postprocess, Postprocess::None, "None");
            ui.radio_value(&mut s.postprocess, Postprocess::Normalize, "Normalize");
            ui.radio_value(&mut s.postprocess, Postprocess::Clamp, "Clamp");
        });

        ui.separator();
        let ready = !self.render.replay.actions.is_empty()
            && self.clickpack.num_sounds != 0
            && !self.is_loading_clickpack();
        ui.add_enabled_ui(ready, |ui| {
            if ui
                .button("Render!")
                .on_disabled_hover_text("Load a clickpack and a replay first")
                .clicked()
            {
                self.render_and_save();
            }
        });
    }
}
