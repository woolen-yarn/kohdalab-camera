//! Operator-confirmed Windows recovery. Never reuse the failed worker.
use super::*;
use camera_lab::continuous_session::Identity;
use std::{
    fs,
    io::{self, Read},
    os::windows::{fs::OpenOptionsExt, process::CommandExt},
    path::Path,
    process::Command,
    sync::{Arc, OnceLock},
};

#[derive(Default)]
pub(super) struct Recovery {
    device: Option<Identity>,
    review: Option<io::Result<Review>>,
    confirmed: bool,
    pub(super) approved: Arc<OnceLock<Review>>,
}

pub(super) struct Review {
    path: PathBuf,
    generation: Vec<u8>,
    port: String,
}

fn marker(path: &Path) -> io::Result<Vec<u8>> {
    // An owner still holding the lock must make this exclusive open fail.
    let file = fs::OpenOptions::new().read(true).share_mode(0).open(path)?;
    let mut bytes = Vec::new();
    file.take(2049).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > 2048 {
        return Err(io::Error::other(
            "Unexpected interlock size. Keep it for manual review.",
        ));
    }
    Ok(bytes)
}

fn connected_path() -> io::Result<PathBuf> {
    let devices: Vec<_> = nusb::list_devices()
        .wait()?
        .filter(|d| d.vendor_id() == 0x0547 && d.product_id() == 0x4d33)
        .collect();
    let [device] = devices.as_slice() else {
        return Err(io::Error::other(
            "Connect only the affected GR300 and try again.",
        ));
    };
    Identity::from_device(device)?.interlock_path()
}

fn require_idle() -> io::Result<()> {
    let system = std::env::var_os("SystemRoot")
        .ok_or_else(|| io::Error::other("Missing Windows directory"))?;
    let output = Command::new(PathBuf::from(system).join("System32/tasklist.exe"))
        .args(["/FO", "CSV", "/NH"])
        .creation_flags(0x08000000)
        .output()?;
    let mut found_self = false;
    for row in csv::ReaderBuilder::new()
        .has_headers(false)
        .from_reader(&output.stdout[..])
        .byte_records()
    {
        let row = row.map_err(io::Error::other)?;
        if row.get(1) == Some(std::process::id().to_string().as_bytes()) {
            found_self = true;
        } else if row.get(0).is_some_and(|name| {
            [
                "KohdaLab Camera.exe",
                "camera-lab.exe",
                "continuous-helper.exe",
                "physical-probe.exe",
            ]
            .iter()
            .any(|other| name.eq_ignore_ascii_case(other.as_bytes()))
        }) {
            return Err(io::Error::other(
                "Another Camera or capture process is running. Close it normally first.",
            ));
        }
    }
    if !output.status.success() || !found_self {
        return Err(io::Error::other(
            "Could not verify the Windows process list.",
        ));
    }
    Ok(())
}

impl Review {
    fn archive(&self, destination: &Path) -> io::Result<()> {
        if marker(&self.path)? != self.generation {
            return Err(io::Error::other(
                "The interlock changed. Review the new session separately.",
            ));
        }
        capability_platform::publish_new_file(&self.path, destination)?;
        if marker(destination)? != self.generation {
            return Err(io::Error::other(
                "Check the archived interlock before continuing.",
            ));
        }
        Ok(())
    }

    fn finish(&self, snapshot: &camera_lab::session::Snapshot) -> io::Result<()> {
        if snapshot.active || !snapshot.restart_disabled || connected_path()? != self.path {
            return Err(io::Error::other(
                "Device or session changed. Recovery canceled.",
            ));
        }
        require_idle()?;
        let root = self.path.parent().unwrap().with_file_name("recovery");
        fs::create_dir_all(&root)?;
        let folder = root.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&folder)?;
        fs::write(
            folder.join("failure.json"),
            camera_lab::failure_record::record(snapshot, "recovery"),
        )?;
        fs::write(
            folder.join("review.txt"),
            format!(
                "Operator confirmed idle. USB port {}. Original evidence: {}\nSHA256: {}",
                self.port,
                snapshot.persistence,
                capability_platform::digest(&self.generation)?
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            ),
        )?;
        self.archive(&folder.join(self.path.file_name().unwrap()))?;
        // A clean process starts at the picker. No automatic USB open or API lease.
        Command::new(std::env::current_exe()?).spawn()?;
        Ok(())
    }

    pub(super) fn after_shutdown(&self, snapshot: &camera_lab::session::Snapshot) {
        if let Err(error) = self.finish(snapshot) {
            rfd::MessageDialog::new()
                .set_title("Camera recovery")
                .set_description(format!(
                    "{error}\nCheck the camera and recovery records before retrying."
                ))
                .set_level(rfd::MessageLevel::Warning)
                .show();
        }
    }
}

impl Recovery {
    pub(super) fn remember(&mut self, source: &Source) {
        self.device = match source {
            Source::Physical(info) => Identity::from_device(info).ok(),
            _ => None,
        };
    }
}

impl App {
    fn recovery_ready(&self) -> bool {
        self.session.restart_disabled
            && !self.session.active
            && !self.fake_only
            && !self.closing
            && !self.busy
            && !self.product.busy()
            && !self.manual_locked()
            && self.recovery.device.is_some()
            && self.recovery.approved.get().is_none()
    }

    pub(super) fn recovery_button(&self, ui: &mut egui::Ui) {
        if self.session.restart_disabled && self.recovery.device.is_some() && !self.fake_only {
            let response = ui
                .add_enabled(self.recovery_ready(), egui::Button::new("Recover camera…"))
                .on_disabled_hover_text(
                    "Wait for capture and saving to finish, then take control.",
                );
            if response.clicked() {
                ui.ctx()
                    .data_mut(|d| d.insert_temp(egui::Id::new("review-camera-lock"), true));
            }
        }
    }

    pub(super) fn recovery_dialog(&mut self, ctx: &egui::Context) {
        if !self.recovery_ready() {
            self.recovery.review = None;
            return;
        }
        if ctx
            .data_mut(|d| d.remove_temp::<bool>(egui::Id::new("review-camera-lock")))
            .unwrap_or(false)
        {
            self.recovery.confirmed = false;
            self.recovery.review = Some((|| {
                let device = self.recovery.device.as_ref().unwrap();
                let path = device.interlock_path()?;
                if !path.try_exists()? {
                    return Err(io::Error::other(
                        "No retained interlock for this camera. Close Camera and check the error details before retrying.",
                    ));
                }
                let generation = marker(&path)?;
                let port = device
                    .ports
                    .iter()
                    .map(u8::to_string)
                    .collect::<Vec<_>>()
                    .join(".");
                Ok(Review {
                    path,
                    generation,
                    port,
                })
            })());
        }
        let Some(review) = &self.recovery.review else {
            return;
        };
        let modal = egui::Modal::new(egui::Id::new("camera-recovery")).show(ctx, |ui| {
            ui.set_width(360.);
            ui.heading("Recover camera");
            ui.separator();
            match review {
                Err(e) => { ui.label(e.to_string()); }
                Ok(review) => {
                    ui.strong(format!("GR300 · USB port {}", review.port));
                    ui.label("Camera will close, archive this interlock and reopen at camera selection. No capture will start.");
                    ui.label("Proceed only if you are responsible for this camera and PC.");
                    ui.checkbox(&mut self.recovery.confirmed, "I reviewed Error details and verified that no other app is using this camera.");
                }
            }
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() { ui.close(); }
                review.is_ok() && ui.add_enabled(self.recovery.confirmed, egui::Button::new("Archive and restart")).clicked()
            }).inner
        });
        if modal.inner {
            if let Some(Ok(review)) = self.recovery.review.take() {
                let _ = self.recovery.approved.set(review);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        } else if modal.should_close() {
            self.recovery.review = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(path: PathBuf) -> Review {
        Review {
            path,
            generation: b"previous".to_vec(),
            port: "2.2".into(),
        }
    }

    #[test]
    fn archive_is_exclusive_and_preserves_generation() {
        let root = tempfile::tempdir().unwrap();
        let lock = root.path().join("device.lock");
        let dest = root.path().join("archive.lock");
        let reviewed = fixture(lock.clone());
        fs::write(&lock, "current").unwrap();
        assert!(reviewed.archive(&dest).is_err());
        assert_eq!(fs::read(&lock).unwrap(), b"current");
        fs::write(&lock, "previous").unwrap();
        let owner = fs::File::open(&lock).unwrap();
        assert!(reviewed.archive(&dest).is_err());
        drop(owner);
        fs::write(&dest, "older").unwrap();
        assert!(reviewed.archive(&dest).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"older");
        let fresh = root.path().join("new.lock");
        reviewed.archive(&fresh).unwrap();
        assert_eq!(fs::read(fresh).unwrap(), b"previous");
        assert!(!lock.exists());
    }

    #[test]
    fn recovery_requires_idle_physical_failure_and_confirmation() {
        let ctx = egui::Context::default();
        let mut app = App::with_exporter(&ctx, |_, _| Ok(()));
        app.session.restart_disabled = true;
        app.session.first_failure = Some("Retained test interlock".into());
        assert!(!app.recovery_ready());
        app.recovery.device = Some(Identity {
            bus: "test".into(),
            ports: vec![2, 2],
        });
        assert!(app.recovery_ready());
        app.session.active = true;
        assert!(!app.recovery_ready());
        app.session.active = false;
        app.busy = true;
        assert!(!app.recovery_ready());
        app.busy = false;
        app.fake_only = true;
        assert!(!app.recovery_ready());
        app.fake_only = false;
        app.session.restart_disabled = false;
        assert!(!app.recovery_ready());
        app.session.restart_disabled = true;
        app.recovery.review = Some(Ok(fixture("unused".into())));
        for _ in 0..3 {
            let out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(520., 360.),
                    )),
                    ..Default::default()
                },
                |ui| {
                    app.failure_visibility(ui);
                    app.recovery_dialog(&ctx);
                },
            );
            if out.shapes.is_empty() {
                continue;
            }
            let mut texts = Vec::new();
            for shape in &out.shapes {
                if let egui::epaint::Shape::Text(t) = &shape.shape {
                    texts.push(t.galley.text());
                }
            }
            if texts.contains(&"Archive and restart") {
                assert!(texts.contains(&"Recover camera…"));
                assert!(texts.contains(&"Cancel"));
                assert!(!app.recovery.confirmed);
                assert!(app.recovery.approved.get().is_none());
                app.worker.close();
                return;
            }
        }
        panic!("Recovery dialog missing at minimum size");
    }

    #[test]
    fn only_checked_confirmation_queues_restart_and_never_moves_during_paint() {
        let ctx = egui::Context::default();
        let mut app = App::with_exporter(&ctx, |_, _| Ok(()));
        app.session.restart_disabled = true;
        app.recovery.device = Some(Identity {
            bus: "test".into(),
            ports: vec![2, 2],
        });
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("device.lock");
        fs::write(&path, "previous").unwrap();
        app.recovery.review = Some(Ok(fixture(path.clone())));
        let mut paint = |events| {
            ctx.run_ui(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(520., 360.),
                    )),
                    ..Default::default()
                },
                |_| app.recovery_dialog(&ctx),
            )
        };
        let mut click = |label: &str| {
            paint(vec![]);
            let out = paint(vec![]);
            let pos = out
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::epaint::Shape::Text(t) if t.galley.text().contains(label) => {
                        let rect = t.visual_bounding_rect();
                        assert!(s.clip_rect.contains(rect.center()));
                        Some(rect.center())
                    }
                    _ => None,
                })
                .expect("visible recovery control");
            for pressed in [true, false] {
                paint(vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ]);
            }
        };
        click("Archive and restart");
        click("I reviewed");
        click("Archive and restart");
        assert!(app.recovery.approved.get().is_some());
        assert_eq!(fs::read(path).unwrap(), b"previous");
        app.worker.close();
    }

    #[test]
    #[ignore = "Dedicated Windows validation host only, enumerates descriptors without opening USB"]
    fn verify_idle_and_gr300_path() {
        require_idle().unwrap();
        println!("Detected lock path {:?}", connected_path().unwrap());
    }
}
