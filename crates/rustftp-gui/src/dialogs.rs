use egui::{Align2, ComboBox, RichText};
use rustftp_core::{
    fmt_bytes, AppSettings, ConflictPolicy, ConnectionProfile, FolderStats, HostKeyProbe,
    ThemeMode,
};

#[derive(Debug, Clone)]
pub struct ProfileDialogState {
    pub editing_index: Option<usize>,
    pub profile: ConnectionProfile,
    pub password: String,
    pub save_password: bool,
    pub error: Option<String>,
}

impl ProfileDialogState {
    pub fn new_empty() -> Self {
        Self {
            editing_index: None,
            profile: ConnectionProfile::default(),
            password: String::new(),
            save_password: true,
            error: None,
        }
    }

    pub fn edit_existing(index: usize, profile: ConnectionProfile) -> Self {
        Self {
            editing_index: Some(index),
            profile,
            password: String::new(),
            save_password: true,
            error: None,
        }
    }
}

pub enum ProfileDialogAction {
    None,
    Cancel,
    Save {
        editing_index: Option<usize>,
        profile: Box<ConnectionProfile>,
        password: String,
        save_password: bool,
    },
    Delete(usize),
}

pub fn show_profile_dialog(
    ctx: &egui::Context,
    state: &mut ProfileDialogState,
) -> ProfileDialogAction {
    let mut action = ProfileDialogAction::None;
    let title = if state.editing_index.is_some() {
        "Edit SFTP connection"
    } else {
        "New SFTP connection"
    };

    egui::Window::new(title)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .min_width(450.0)
        .show(ctx, |ui| {
            egui::Grid::new("profile_grid")
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(ui, |ui| {
                    ui.label("Connection name:");
                    ui.add(egui::TextEdit::singleline(&mut state.profile.name).desired_width(290.0));
                    ui.end_row();

                    ui.label("Hostname:");
                    ui.add(egui::TextEdit::singleline(&mut state.profile.host).desired_width(290.0));
                    ui.end_row();

                    ui.label("Port:");
                    ui.add(egui::DragValue::new(&mut state.profile.port).range(1..=65535));
                    ui.end_row();

                    ui.label("Username:");
                    ui.add(egui::TextEdit::singleline(&mut state.profile.user).desired_width(290.0));
                    ui.end_row();

                    ui.label("Starting remote folder:");
                    ui.add(
                        egui::TextEdit::singleline(&mut state.profile.start_path)
                            .desired_width(290.0),
                    );
                    ui.end_row();

                    ui.label("Starting local folder:");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut state.profile.local_path)
                                .desired_width(220.0),
                        );
                        if ui.button("Browse...").clicked() {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                state.profile.local_path = dir.to_string_lossy().to_string();
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("SSH private key (optional):");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut state.profile.key_file)
                                .desired_width(220.0),
                        );
                        if ui.button("Browse...").clicked() {
                            if let Some(f) = rfd::FileDialog::new().pick_file() {
                                state.profile.key_file = f.to_string_lossy().to_string();
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("Known hosts file (optional):");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut state.profile.known_hosts)
                                .desired_width(220.0),
                        );
                        if ui.button("Browse...").clicked() {
                            if let Some(f) = rfd::FileDialog::new().pick_file() {
                                state.profile.known_hosts = f.to_string_lossy().to_string();
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("Password:");
                    ui.add(
                        egui::TextEdit::singleline(&mut state.password)
                            .password(true)
                            .hint_text("Leave empty to keep saved password")
                            .desired_width(290.0),
                    );
                    ui.end_row();

                    ui.label("");
                    ui.checkbox(
                        &mut state.save_password,
                        "Store password securely in OS keyring",
                    );
                    ui.end_row();
                });

            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "On first connection, you will be asked to trust the server's SSH host-key fingerprint. The key is pinned and verified on future connections.",
                )
                .small()
                .weak(),
            );

            if let Some(err) = &state.error {
                ui.add_space(4.0);
                ui.colored_label(egui::Color32::from_rgb(200, 50, 50), err);
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if let Some(idx) = state.editing_index {
                    if ui.button("Delete profile").clicked() {
                        action = ProfileDialogAction::Delete(idx);
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Cancel").clicked() {
                        action = ProfileDialogAction::Cancel;
                    }
                    if ui.button("Save").clicked() {
                        let name = state.profile.name.trim();
                        let host = state.profile.host.trim();
                        let user = state.profile.user.trim();
                        if name.is_empty() || host.is_empty() || user.is_empty() {
                            state.error = Some(
                                "Connection name, hostname, and username are required.".to_string(),
                            );
                        } else {
                            let mut p = state.profile.clone();
                            p.name = name.to_string();
                            p.host = host.to_string();
                            p.user = user.to_string();
                            if p.start_path.trim().is_empty() {
                                p.start_path = "/".to_string();
                            }
                            action = ProfileDialogAction::Save {
                                editing_index: state.editing_index,
                                profile: Box::new(p),
                                password: state.password.clone(),
                                save_password: state.save_password,
                            };
                        }
                    }
                });
            });
        });

    action
}

pub enum SettingsDialogAction {
    None,
    Cancel,
    Save(AppSettings),
}

pub fn show_settings_dialog(
    ctx: &egui::Context,
    draft: &mut AppSettings,
) -> SettingsDialogAction {
    let mut action = SettingsDialogAction::None;

    egui::Window::new("Settings")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .min_width(420.0)
        .show(ctx, |ui| {
            egui::Grid::new("settings_grid")
                .num_columns(2)
                .spacing([14.0, 8.0])
                .show(ui, |ui| {
                    ui.label("Maximum transfer slots:");
                    ui.add(egui::DragValue::new(&mut draft.max_slots).range(1..=32));
                    ui.end_row();

                    ui.label("Multipart threshold:");
                    ui.add(
                        egui::DragValue::new(&mut draft.multipart_threshold_mb)
                            .range(1..=102_400)
                            .suffix(" MB"),
                    );
                    ui.end_row();

                    ui.label("Multipart chunk size:");
                    ui.add(
                        egui::DragValue::new(&mut draft.chunk_size_mb)
                            .range(1..=512)
                            .suffix(" MB"),
                    );
                    ui.end_row();

                    ui.label("SFTP pipeline depth:");
                    ui.add(egui::DragValue::new(&mut draft.pipeline_depth).range(1..=128));
                    ui.end_row();

                    ui.label("");
                    ui.checkbox(
                        &mut draft.multipart_upload,
                        "Enable multipart SFTP uploads (server dependent)",
                    );
                    ui.end_row();

                    ui.label("");
                    ui.checkbox(
                        &mut draft.ssh_acceleration,
                        "Enable SSH shell acceleration (fast scan & quick delete)",
                    );
                    ui.end_row();

                    ui.label("Appearance:");
                    ComboBox::from_id_salt("theme_combo")
                        .selected_text(match draft.theme {
                            ThemeMode::Light => "Light",
                            ThemeMode::Dark => "Dark",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut draft.theme, ThemeMode::Light, "Light");
                            ui.selectable_value(&mut draft.theme, ThemeMode::Dark, "Dark");
                        });
                    ui.end_row();
                });

            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "All transfer slots draw from a single unified work-stealing queue, mixing whole small files and chunks of large files to keep throughput saturated.",
                )
                .small()
                .weak(),
            );
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(
                    RichText::new(format!(
                        "ruStFTP {} is released into the public domain under",
                        rustftp_core::version()
                    ))
                    .small()
                    .weak(),
                );
                ui.hyperlink_to(
                    RichText::new("The Unlicense").small(),
                    "https://unlicense.org",
                );
                ui.label(RichText::new("•").small().weak());
                ui.hyperlink_to(
                    RichText::new("GitHub Repository").small(),
                    "https://github.com/candre23/ruStFTP",
                );
            });
            ui.add_space(10.0);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Cancel").clicked() {
                    action = SettingsDialogAction::Cancel;
                }
                if ui.button("OK").clicked() {
                    let mut saved = draft.clone();
                    saved.clamp();
                    action = SettingsDialogAction::Save(saved);
                }
            });
        });

    action
}

pub enum HostKeyAction {
    None,
    Trust,
    Reject,
}

pub fn show_host_key_dialog(ctx: &egui::Context, probe: &HostKeyProbe) -> HostKeyAction {
    let mut action = HostKeyAction::None;
    egui::Window::new("New SSH server identity")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .min_width(440.0)
        .show(ctx, |ui| {
            ui.label(format!(
                "First connection to {}:{}.",
                probe.host, probe.port
            ));
            ui.add_space(6.0);
            ui.label("Server host-key fingerprint:");
            ui.monospace(&probe.fingerprint);
            ui.add_space(6.0);
            ui.label("Verify this fingerprint with the server administrator if possible.\nTrust this server and remember its key?");
            ui.add_space(10.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("No").clicked() {
                    action = HostKeyAction::Reject;
                }
                if ui.button("Trust & Connect").clicked() {
                    action = HostKeyAction::Trust;
                }
            });
        });
    action
}

pub enum InvalidNamesAction {
    None,
    Cancel,
    RenameAndContinue,
}

pub fn show_invalid_names_dialog(
    ctx: &egui::Context,
    invalid_names: &[(String, String)],
    is_download: bool,
) -> InvalidNamesAction {
    let mut action = InvalidNamesAction::None;
    let target_label = if is_download {
        "local OS"
    } else {
        "remote server"
    };

    egui::Window::new("Illegal characters in filenames")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .min_width(480.0)
        .max_width(640.0)
        .show(ctx, |ui| {
            ui.label(format!(
                "{} file or folder name(s) contain characters not allowed by the {target_label}:",
                invalid_names.len()
            ));
            ui.add_space(6.0);

            egui::ScrollArea::vertical()
                .max_height(150.0)
                .show(ui, |ui| {
                    for (orig, clean) in invalid_names.iter().take(20) {
                        ui.monospace(format!("{orig}  ->  {clean}"));
                    }
                    if invalid_names.len() > 20 {
                        ui.label(
                            RichText::new(format!(
                                "...and {} more",
                                invalid_names.len() - 20
                            ))
                            .small()
                            .weak(),
                        );
                    }
                });

            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "Would you like ruStFTP to automatically rename these items on the destination using safe characters? Original source names will not be modified.",
                )
                .small()
                .weak(),
            );
            ui.add_space(10.0);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Cancel").clicked() {
                    action = InvalidNamesAction::Cancel;
                }
                if ui.button("Rename & Continue").clicked() {
                    action = InvalidNamesAction::RenameAndContinue;
                }
            });
        });

    action
}

pub enum ConflictAction {
    None,
    Cancel,
    Proceed(ConflictPolicy),
}

pub fn show_conflict_dialog(
    ctx: &egui::Context,
    collisions: &[String],
    selected: &mut ConflictPolicy,
) -> ConflictAction {
    let mut action = ConflictAction::None;
    egui::Window::new("Destination conflicts")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .min_width(430.0)
        .show(ctx, |ui| {
            let examples: Vec<&str> = collisions.iter().take(4).map(|s| s.as_str()).collect();
            let extra = if collisions.len() > 4 {
                format!(" (and {} more)", collisions.len() - 4)
            } else {
                String::new()
            };
            ui.label(format!(
                "{} existing destination file(s):\n{}{}",
                collisions.len(),
                examples.join(", "),
                extra
            ));
            ui.add_space(6.0);
            ui.label("How should these files be handled? Directories are merged.");
            ui.add_space(6.0);
            for policy in [
                ConflictPolicy::SkipExisting,
                ConflictPolicy::OverwriteIfSizeDiffers,
                ConflictPolicy::OverwriteAll,
            ] {
                ui.radio_value(selected, policy, policy.to_string());
            }
            ui.add_space(10.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Cancel").clicked() {
                    action = ConflictAction::Cancel;
                }
                if ui.button("Start Transfer").clicked() {
                    action = ConflictAction::Proceed(*selected);
                }
            });
        });
    action
}

pub fn show_properties_dialog(
    ctx: &egui::Context,
    path: &str,
    stats: &FolderStats,
    ssh_accel: Option<bool>,
) -> bool {
    let mut close = false;
    egui::Window::new("Folder properties")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .min_width(360.0)
        .show(ctx, |ui| {
            ui.monospace(path);
            ui.add_space(8.0);
            ui.label(format!("Files: {}", stats.files));
            ui.label(format!("Subfolders: {}", stats.folders));
            ui.label(format!(
                "Total size: {} ({} bytes)",
                fmt_bytes(stats.total_bytes),
                stats.total_bytes
            ));
            if let Some(accel) = ssh_accel {
                ui.label(
                    RichText::new(if accel {
                        "Calculated via SSH shell acceleration"
                    } else {
                        "Calculated via SFTP walk"
                    })
                    .small()
                    .weak(),
                );
            }
            ui.add_space(10.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("OK").clicked() {
                    close = true;
                }
            });
        });
    close
}
