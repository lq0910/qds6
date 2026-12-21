//! 功能：按任务组织配置导出、外部导入、恢复和本机回滚；时间：2026-11-11；作者：lq。

use super::*;
use qds6_services::backup::BackupCredentials;

/// 功能：保存选择和授权确认复用同一个导出请求，口令在请求释放时清零；时间：2026-12-21；作者：lq。
struct BackupExport {
    path: PathBuf,
    password: Option<Zeroizing<String>>,
    include_credentials: bool,
}

/// 功能：每次后台步骤只能静默检查、授权一项或写入用户选定的范围；时间：2026-12-21；作者：lq。
enum BackupExportStep {
    Collect,
    AuthorizeNext(BackupCredentials),
    WriteAvailable(BackupCredentials),
}

/// 功能：区分写入结果和凭据备份确认，明确汇报未包含的凭据；时间：2026-12-21；作者：lq。
enum BackupExportResult {
    Written { path: PathBuf, omitted: usize },
    Review(BackupExport, BackupCredentials),
}

// 功能：通过平台对话框响应验证选择、取消和预览失效，不读取用户文件；时间：2026-11-11；作者：lq。
#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::Workbench;
    use gpui_kit::{AppContext, TestAppContext, WindowOptions};

    /// 功能：选择新路径清空旧预览，取消保留预览，忙碌时禁止再打开对话框；时间：2026-11-11；作者：lq。
    #[test]
    fn backup_picker_selection_and_cancellation() {
        let temporary = std::env::temp_dir().join(format!("qds6-picker-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&temporary).unwrap();
        let mut cx = TestAppContext::single();
        cx.skip_drawing();
        cx.update(gpui_kit::init);
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| {
                    Workbench::new_with_store(
                        Some(temporary.join("connections.sqlite3")),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        let selected = temporary.join("中文备份.json");
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |state, cx| {
                state.services.backup_mode = 1;
                state.services.preview = Some(qds6_services::backup::Configuration::new(&[]));
                state.services.import_report = vec!["旧报告".into()];
                state.choose_backup_file(window, cx);
            });
        })
        .unwrap();
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(|options| {
            assert!(options.files && !options.directories && !options.multiple);
            Some(vec![selected.clone()])
        });
        cx.run_until_parked();
        cx.read(|cx| {
            let state = view.read(cx);
            assert_eq!(
                state.services.backup_path.read(cx).value().as_str(),
                selected.to_str().unwrap()
            );
            assert!(state.services.preview.is_none());
            assert!(state.services.import_report.is_empty());
        });
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |state, cx| {
                state.services.backup_mode = 2;
                state.services.preview = Some(qds6_services::backup::Configuration::new(&[]));
                state.choose_backup_file(window, cx);
            });
        })
        .unwrap();
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(|_| None);
        cx.run_until_parked();
        cx.read(|cx| {
            let state = view.read(cx);
            assert_eq!(
                state.services.backup_path.read(cx).value().as_str(),
                selected.to_str().unwrap()
            );
            assert!(state.services.preview.is_some());
        });
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |state, cx| {
                state.services.busy = true;
                state.choose_backup_file(window, cx);
            });
        })
        .unwrap();
        assert!(!cx.did_prompt_for_paths());
        drop(cx);
        std::fs::remove_dir_all(temporary).unwrap();
    }

    /// 功能：空路径可直接打开系统保存面板，取消不写文件，配置导出不访问凭据；时间：2026-12-21；作者：lq。
    #[test]
    fn backup_export_uses_save_panel_and_excludes_credentials() {
        let temporary =
            std::env::temp_dir().join(format!("qds6-export-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&temporary).unwrap();
        let mut cx = TestAppContext::single();
        cx.skip_drawing();
        cx.update(gpui_kit::init);
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| {
                    Workbench::new_with_store(
                        Some(temporary.join("connections.sqlite3")),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |state, cx| {
                let mut profile = qds6_core::ConnectionProfile::new(qds6_core::Protocol::Ssh);
                profile.name = "fixture".into();
                profile.host = "localhost".into();
                profile.username = "fixture-user".into();
                profile.credential = Some(qds6_core::CredentialRef(uuid::Uuid::new_v4()));
                state.profiles = vec![profile];
                state.services.include_credentials = true;
                state.export_configuration(false, window, cx);
            });
        })
        .unwrap();
        cx.simulate_new_path_selection(|_| None);
        cx.run_until_parked();
        let selected = temporary.join("连接备份.json");
        assert!(!selected.exists());

        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |state, cx| {
                assert!(!state.services.busy);
                assert!(
                    state
                        .services
                        .backup_export_path
                        .read(cx)
                        .value()
                        .is_empty()
                );
                state.export_configuration(false, window, cx);
            });
        })
        .unwrap();
        cx.simulate_new_path_selection(|_| Some(selected.clone()));
        cx.run_until_parked();
        let config =
            qds6_services::backup::decode(&std::fs::read(&selected).unwrap(), None).unwrap();
        assert_eq!(config.profiles.len(), 1);
        assert!(config.profiles[0].credential.is_none());
        assert!(config.secrets.is_empty());

        // 功能：模拟钥匙串要求授权后的明确选择，校验降为不含密码时仍生成加密备份；时间：2026-12-21；作者：lq。
        let encrypted = temporary.join("加密备份.json");
        let password = "fixture-backup-password";
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |state, cx| {
                state.services.backup_export_path.update(cx, |input, cx| {
                    input.set_value(encrypted.display().to_string(), window, cx);
                });
                state.services.backup_password.update(cx, |input, cx| {
                    input.set_value(password, window, cx);
                });
                state.export_configuration(true, window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert!(!encrypted.exists());
        let (_, detail) = cx.pending_prompt().unwrap();
        assert!(detail.contains("1 个连接的凭据暂不可读"));
        cx.simulate_prompt_answer("导出不含密码的备份");
        cx.run_until_parked();
        let bytes = std::fs::read(&encrypted).unwrap();
        assert!(qds6_services::backup::decode(&bytes, None).is_err());
        let config = qds6_services::backup::decode(&bytes, Some(password)).unwrap();
        assert_eq!(config.profiles.len(), 1);
        assert!(config.secrets.is_empty());
        drop(cx);
        std::fs::remove_dir_all(temporary).unwrap();
    }

    /// 功能：含密码预览的最终确认只显示数量，取消不写连接、Keychain 或恢复点；时间：2026-11-11；作者：lq。
    #[test]
    fn password_import_confirmation_cancel_keeps_preview_without_writing() {
        let temporary =
            std::env::temp_dir().join(format!("qds6-import-cancel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&temporary).unwrap();
        let mut cx = TestAppContext::single();
        cx.skip_drawing();
        cx.update(gpui_kit::init);
        let (handle, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| {
                    Workbench::new_with_store(
                        Some(temporary.join("connections.sqlite3")),
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
        });
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |state, cx| {
                let mut profile = qds6_core::ConnectionProfile::new(qds6_core::Protocol::MySql);
                profile.name = "fixture import".into();
                profile.host = "localhost".into();
                let mut config = qds6_services::backup::Configuration::new(&[profile.clone()]);
                config
                    .secrets
                    .insert(profile.id, "public-test-secret".into());
                state.services.preview = Some(config);
                state.services.backup_mode = 1;
                state.confirm_configuration_restore(window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        let (title, detail) = cx.pending_prompt().unwrap();
        assert!(title.contains("导入"));
        assert!(detail.contains("1 个密码"));
        assert!(!detail.contains("public-test-secret"));
        cx.simulate_prompt_answer("取消");
        cx.run_until_parked();
        cx.read(|cx| {
            let state = view.read(cx);
            assert!(state.profiles.is_empty());
            assert_eq!(state.services.preview.as_ref().unwrap().secrets.len(), 1);
            assert!(!state.services.busy);
        });
        assert!(!std::fs::read_dir(&temporary).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("before-restore")
        }));
        drop(cx);
        std::fs::remove_dir_all(temporary).unwrap();
    }
}

impl Workbench {
    /// 功能：每次只展示一种操作流程，预览与危险确认跟随当前任务；时间：2026-11-11；作者：lq。
    pub fn backup_page(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mode = self.services.backup_mode;
        let modes = TabBar::new("backup-modes")
            .segmented()
            .selected_index(mode)
            .children(
                ["导出与备份", "从其他工具导入", "恢复与回滚"]
                    .map(|label| Tab::new().label(label).disabled(self.services.busy)),
            )
            .on_click(cx.listener(|this, index: &usize, _, cx| {
                this.services.backup_mode = *index;
                this.services.preview = None;
                this.services.import_report.clear();
                cx.notify();
            }));
        let mut content = v_flex().gap_5();
        if mode == 1 {
            let mut sources = h_flex().gap_2().flex_wrap();
            for (index, (id, label)) in [
                ("import-putty", "PuTTY"),
                ("import-finalshell", "FinalShell"),
                ("import-filezilla", "FileZilla"),
                ("import-navicat", "Navicat"),
                // 功能：复用连接导入的路径选择、兼容报告及最终确认；时间：2026-11-27；作者：lq。
                ("import-openssh", "OpenSSH"),
            ]
            .into_iter()
            .enumerate()
            {
                sources = sources.child(
                    Button::new(id)
                        .small()
                        .label(label)
                        .selected(index == self.services.import_source)
                        .disabled(self.services.busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.services.import_source = index;
                            this.services.preview = None;
                            this.services.import_report.clear();
                            cx.notify();
                        })),
                );
            }
            content = content
                .child(Self::section_heading(
                    "选择来源",
                    // 功能：按来源准确声明密码迁移能力，不将暂不支持说成技术不可迁移；时间：2026-11-11；作者：lq。
                    if matches!(self.services.import_source, 1 | 3) {
                        "连接与账号一并导入；已识别的保存密码确认后写入系统凭据库，私钥需重新选择。"
                    } else if self.services.import_source == 4 {
                        "选择 ~/.ssh/config，预览具体 Host 别名和单跳配置。"
                    } else {
                        "迁移受支持的连接字段与账号；此来源的密码需补填，私钥需重新选择。"
                    },
                    cx,
                ))
                .child(sources);
        }
        content = content.child(
            v_flex()
                .gap_2()
                .child(div().text_xs().child(if mode == 0 {
                    "保存到文件"
                } else {
                    "导入 / 备份文件"
                }))
                .child(
                    // 功能：导出打开保存面板，导入和恢复打开文件面板；时间：2026-12-21；作者：lq。
                    h_flex()
                        .gap_2()
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(if mode == 0 {
                                    &self.services.backup_export_path
                                } else {
                                    &self.services.backup_path
                                })
                                .id("backup-file-path")
                                .aria_label(if mode == 0 {
                                    "保存路径"
                                } else {
                                    "配置文件路径"
                                })
                                .disabled(self.services.busy),
                            ),
                        )
                        .child(
                            Button::new("choose-backup-file")
                                .icon(UiIcon::FolderOpen)
                                .label(if mode == 0 {
                                    "选择保存位置…"
                                } else {
                                    "选择文件…"
                                })
                                .disabled(self.services.busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if mode == 0 {
                                        this.choose_backup_destination(None, window, cx);
                                    } else {
                                        this.choose_backup_file(window, cx);
                                    }
                                })),
                        ),
                ),
        );
        if mode != 1 {
            content = content.child(
                v_flex()
                    .gap_2()
                    .child(div().text_xs().child(if mode == 0 {
                        "加密备份口令"
                    } else {
                        "解密口令（加密备份必填）"
                    }))
                    .child(
                        Input::new(&self.services.backup_password)
                            .aria_label("备份口令")
                            .disabled(self.services.busy),
                    ),
            );
        }
        if mode == 0 {
            content = content
                .child(
                    Checkbox::new("include-credentials")
                        .label("在加密备份中包含已保存密码 / 私钥口令")
                        .checked(self.services.include_credentials)
                        .disabled(self.services.busy)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.services.include_credentials = *checked;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("配置导出始终不含凭据；加密备份不包含私钥文件、查询历史及草稿。"),
                )
                .child(
                    h_flex()
                        .gap_3()
                        .flex_wrap()
                        .child(
                            Button::new("export-encrypted")
                                .primary()
                                .icon(UiIcon::Lock)
                                .label("创建加密备份")
                                .disabled(self.services.busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.export_configuration(true, window, cx)
                                })),
                        )
                        .child(
                            Button::new("export-config")
                                .icon(UiIcon::Download)
                                .label("仅导出连接配置")
                                .disabled(self.services.busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.export_configuration(false, window, cx)
                                })),
                        ),
                );
        } else if mode == 1 {
            content = content.child(
                Button::new("preview-import")
                    .primary()
                    .label("解析并预览导入")
                    .disabled(self.services.busy)
                    .on_click(cx.listener(|this, _, window, cx| this.preview_import(window, cx))),
            );
        } else {
            content = content
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(
                            "先读取文件并核对预览，确认后才会修改连接。恢复不会自动连接服务器。",
                        ),
                )
                .child(
                    h_flex().child(
                        Button::new("preview-config")
                            .primary()
                            .label("读取并预览恢复")
                            .disabled(self.services.busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.preview_configuration(window, cx)
                            })),
                    ),
                );
        }
        if mode != 0 {
            content = content.when_some(self.services.preview.as_ref(), |v, preview| {
                let mut rows = v_flex().gap_1();
                for profile in preview.profiles.iter().take(20) {
                    rows = rows.child(
                        h_flex()
                            .min_w_0()
                            .py_2()
                            .gap_3()
                            .items_center()
                            .child(Icon::new(protocol_icon(profile.protocol)).small())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().text_ellipsis().child(profile.name.clone()))
                                    // 功能：逐连接显示凭据状态，界面只查询是否存在，不读取明文；时间：2026-11-11；作者：lq。
                                    .when(
                                        mode == 1 && matches!(self.services.import_source, 1 | 3),
                                        |v| {
                                            v.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(
                                                        if preview.secrets.contains_key(&profile.id)
                                                        {
                                                            "密码可迁移"
                                                        } else {
                                                            "认证信息需补全，详见兼容报告"
                                                        },
                                                    ),
                                            )
                                        },
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("{}:{}", profile.host, profile.port)),
                            ),
                    );
                }
                v.child(
                    v_flex()
                        .pt_5()
                        .gap_4()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .child(div().font_semibold().child(format!(
                            "预览 · {} 个连接 · {} 个密码可迁移",
                            preview.profiles.len(),
                            preview.secrets.len()
                        )))
                        .child(rows)
                        .when(preview.profiles.len() > 20, |v| {
                            v.child(div().text_xs().child("仅展示前 20 个连接。"))
                        })
                        .when(!self.services.import_report.is_empty(), |v| {
                            v.child(
                                v_flex()
                                    .gap_2()
                                    .child(div().text_sm().font_semibold().child("兼容报告"))
                                    .children(self.services.import_report.iter().take(20).map(
                                        |warning| {
                                            div()
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(warning.clone())
                                        },
                                    )),
                            )
                        })
                        .child(
                            Checkbox::new("replace-restore")
                                .label("替换全部现有连接（默认按 ID 合并）")
                                .checked(self.services.replace)
                                .disabled(self.services.busy)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    this.services.replace = *checked;
                                    cx.notify();
                                })),
                        )
                        .child(
                            h_flex()
                                .gap_3()
                                .items_center()
                                .flex_wrap()
                                .child(
                                    Button::new("confirm-restore")
                                        .primary()
                                        .label(if mode == 1 {
                                            "确认导入…"
                                        } else {
                                            "确认恢复…"
                                        })
                                        .disabled(self.services.busy)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm_configuration_restore(window, cx)
                                        })),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child("写入前自动保存本机快照"),
                                ),
                        ),
                )
            });
        }
        if mode == 2 {
            content = content.child(
                v_flex()
                    .mt_3()
                    .pt_5()
                    .gap_3()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(Self::section_heading(
                        "本机快照回滚",
                        "仅适用于同一 Mac；在上方选择快照文件，凭据仍依赖原 Keychain。",
                        cx,
                    ))
                    .child(
                        h_flex().child(
                            Button::new("rollback-local-snapshot")
                                .ghost()
                                .small()
                                .label("回滚所选本机快照…")
                                .disabled(self.services.busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.rollback_configuration(window, cx)
                                })),
                        ),
                    ),
            );
        }
        div()
            .id("backup-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(820.))
                    .p_6()
                    .gap_6()
                    .child(
                        v_flex()
                            .gap_2()
                            .child(div().text_xl().font_semibold().child("导入与备份"))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("迁移连接配置，或为当前工作区创建可恢复的备份。"),
                            ),
                    )
                    .child(h_flex().child(modes))
                    .child(content),
            )
    }

    /// 功能：原生单文件选择用于外部导入和备份恢复，取消保留路径与预览；时间：2026-11-11；作者：lq。
    fn choose_backup_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.services.busy {
            return;
        }
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择导入或备份文件".into()),
        });
        cx.spawn_in(window, async move |this, cx| match paths.await {
            Ok(Ok(Some(paths))) => {
                if let Some(path) = paths.first() {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.services.backup_path.update(cx, |input, cx| {
                            input.set_value(path.display().to_string(), window, cx)
                        });
                        this.services.preview = None;
                        this.services.import_report.clear();
                        this.error = false;
                        this.status = "文件已选择，请解析并核对预览后再确认写入".into();
                        cx.notify();
                    });
                }
            }
            Ok(Ok(None)) => {}
            _ => {
                let _ = this.update(cx, |this, cx| {
                    this.status = "无法打开文件选择器，请重试或粘贴文件路径".into();
                    this.error = true;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// 功能：原生保存面板提供默认文件名，取消时保留输入且不触发备份；时间：2026-12-21；作者：lq。
    fn choose_backup_destination(
        &mut self,
        export: Option<BackupExport>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.services.busy || self.groups.busy {
            return;
        }
        let current = self.services.backup_export_path.read(cx).value();
        let current = std::path::Path::new(current.as_str());
        let directory = current
            .parent()
            .filter(|path| path.is_absolute())
            .map(std::path::Path::to_path_buf)
            .or_else(|| {
                directories::UserDirs::new()
                    .map(|dirs| dirs.download_dir().unwrap_or(dirs.home_dir()).to_path_buf())
            })
            .unwrap_or_else(std::env::temp_dir);
        let prefix = if export.as_ref().is_some_and(|job| job.password.is_none()) {
            "qds6-config"
        } else {
            "qds6-backup"
        };
        let filename = format!(
            "{prefix}-{}.json",
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        );
        let filename = current
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&filename);
        let selection = cx.prompt_for_new_path(&directory, Some(filename));
        self.services.busy = true;
        cx.spawn_in(window, async move |this, cx| {
            let selection = selection.await;
            let _ = this.update_in(cx, move |this, window, cx| {
                this.services.busy = false;
                match selection {
                    Ok(Ok(Some(path))) => {
                        this.services.backup_export_path.update(cx, |input, cx| {
                            input.set_value(path.display().to_string(), window, cx)
                        });
                        if let Some(mut export) = export {
                            export.path = path;
                            this.run_backup_export(export, BackupExportStep::Collect, window, cx);
                        }
                    }
                    Ok(Ok(None)) => {}
                    _ => {
                        this.status = "无法打开保存对话框，请重试或粘贴完整路径".into();
                        this.error = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 功能：先校验加密口令，留空保存路径时直接打开系统面板；时间：2026-12-21；作者：lq。
    fn export_configuration(
        &mut self,
        encrypted: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.services.busy || self.groups.busy {
            return;
        }
        let password = encrypted
            .then(|| Zeroizing::new(self.services.backup_password.read(cx).value().to_string()));
        if let Some(password) = &password
            && let Err(error) = backup::validate_export_password(password)
        {
            self.status = error.into();
            self.error = true;
            cx.notify();
            return;
        }
        let path = self.services.backup_export_path.read(cx).value();
        let export = BackupExport {
            path: PathBuf::from(path.as_str()),
            password,
            include_credentials: encrypted && self.services.include_credentials,
        };
        if path.trim().is_empty() {
            self.choose_backup_destination(Some(export), window, cx);
        } else {
            self.run_backup_export(export, BackupExportStep::Collect, window, cx);
        }
    }

    /// 功能：后台检查目标、按当前步骤读取凭据并排他写入，缺失时确认导出范围；时间：2026-12-21；作者：lq。
    fn run_backup_export(
        &mut self,
        export: BackupExport,
        step: BackupExportStep,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let profiles = self.profiles.clone();
        self.service_job(
            "正在导出…",
            move || {
                match std::fs::symlink_metadata(&export.path) {
                    Ok(_) => return Err("文件已存在，请选择新的保存位置或文件名".into()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err("无法访问保存位置，请选择其他目录".into()),
                }
                let (credentials, write_confirmed) = match step {
                    BackupExportStep::Collect if export.include_credentials => {
                        (Some(BackupCredentials::collect(&profiles)?), false)
                    }
                    BackupExportStep::Collect => (None, false),
                    BackupExportStep::AuthorizeNext(mut credentials) => {
                        credentials.authorize_next();
                        (Some(credentials), false)
                    }
                    BackupExportStep::WriteAvailable(credentials) => (Some(credentials), true),
                };
                let (config, omitted) = if let Some(credentials) = credentials {
                    let omitted = credentials.pending_count() + credentials.unavailable_count();
                    if omitted > 0 && !write_confirmed {
                        return Ok(BackupExportResult::Review(export, credentials));
                    }
                    (credentials.config, omitted)
                } else {
                    (Configuration::new(&profiles), 0)
                };
                backup::write_new(
                    &export.path,
                    &backup::encode(
                        &config,
                        export.password.as_ref().map(|value| value.as_str()),
                    )?,
                )?;
                Ok(BackupExportResult::Written {
                    path: export.path,
                    omitted,
                })
            },
            |this, result, window, cx| match result {
                BackupExportResult::Written { path, omitted } => {
                    this.services.backup_export_path.update(cx, |input, cx| {
                        input.set_value("", window, cx);
                    });
                    this.status = if omitted == 0 {
                        format!("文件已导出到 {}", path.display()).into()
                    } else {
                        format!(
                            "备份已保存 · {omitted} 个连接的凭据未包含 · {}",
                            path.display()
                        )
                        .into()
                    };
                }
                BackupExportResult::Review(export, credentials) => {
                    this.confirm_backup_credentials(export, credentials, window, cx);
                }
            },
            window,
            cx,
        );
    }

    /// 功能：列出本次含凭据范围，只有明确选择当前项才打开一次系统授权；时间：2026-12-21；作者：lq。
    fn confirm_backup_credentials(
        &mut self,
        export: BackupExport,
        credentials: BackupCredentials,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let available = credentials.config.secrets.len();
        let pending = credentials.pending_count();
        let unavailable = credentials.unavailable_count();
        let next = credentials.next_name();
        let write_label = if available == 0 {
            "导出不含密码的备份"
        } else {
            "仅导出已读取的凭据"
        };
        let mut detail = format!(
            "已读取 {available} 个连接的凭据，{pending} 个待授权，{unavailable} 个连接的凭据暂不可读。备份仍会保存全部连接配置。"
        );
        let mut buttons = vec!["取消", write_label];
        if let Some(name) = next {
            detail.push_str(&format!("\n\n下一项：{name}。选择授权只会询问这一项。"));
            buttons.push("授权这一项…");
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            "确认备份包含的凭据",
            Some(&detail),
            &buttons,
            cx,
        );
        self.services.busy = true;
        cx.spawn_in(window, async move |this, cx| {
            let choice = answer.await;
            let _ = this.update_in(cx, move |this, window, cx| {
                this.services.busy = false;
                match choice {
                    Ok(1) => this.run_backup_export(
                        export,
                        BackupExportStep::WriteAvailable(credentials),
                        window,
                        cx,
                    ),
                    Ok(2) => this.run_backup_export(
                        export,
                        BackupExportStep::AuthorizeNext(credentials),
                        window,
                        cx,
                    ),
                    _ => this.status = "已取消备份".into(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 功能：仅预览所选来源文件，兼容报告和连接清单核对后再写入；时间：2026-11-11；作者：lq。
    fn preview_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = [
            qds6_services::migration::Source::Putty,
            qds6_services::migration::Source::FinalShell,
            qds6_services::migration::Source::FileZilla,
            qds6_services::migration::Source::Navicat,
            qds6_services::migration::Source::OpenSsh,
        ][self.services.import_source];
        let path = PathBuf::from(self.services.backup_path.read(cx).value().as_str());
        // 功能：只对 Navicat 重新导入匹配旧版遗漏数据库名的连接，不提前修改本机配置；时间：2026-11-11；作者：lq。
        let existing = self.profiles.clone();
        self.services.preview = None;
        self.services.import_report.clear();
        self.service_job(
            "正在解析导入预览…",
            move || {
                let mut preview =
                    qds6_services::migration::preview(source, &backup::read_bounded(&path)?)?;
                if matches!(source, qds6_services::migration::Source::Navicat) {
                    preview.reuse_legacy_navicat_ids(&existing);
                }
                Ok(preview)
            },
            |this, preview, _, _| {
                this.services.import_report = preview.warnings;
                this.services.preview = Some(preview.config);
                this.services.replace = false;
                this.status = "解析完成，请核对预览和兼容报告，再确认导入".into();
            },
            window,
            cx,
        );
    }

    /// 功能：读取和校验备份仅建立预览，不触发恢复；时间：2026-11-11；作者：lq。
    fn preview_configuration(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.services.preview = None;
        self.services.import_report.clear();
        let path = PathBuf::from(self.services.backup_path.read(cx).value().as_str());
        let password = Zeroizing::new(self.services.backup_password.read(cx).value().to_string());
        self.service_job(
            "正在校验文件…",
            move || backup::decode(&backup::read_bounded(&path)?, Some(&password)),
            |this, config, _, _| {
                this.status = format!("预览：{} 个连接；尚未写入", config.profiles.len()).into();
                this.services.preview = Some(config);
            },
            window,
            cx,
        );
    }

    /// 功能：保持本机快照回滚的原生确认和后台事务边界；时间：2026-11-11；作者：lq。
    fn rollback_configuration(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = PathBuf::from(self.services.backup_path.read(cx).value().as_str());
        let storage = self.storage_path.clone();
        let answer = window.prompt(
            PromptLevel::Warning,
            "回滚本机快照？",
            Some("将替换全部连接并保留当前状态快照。只适用于同一 Mac，凭据仍依赖原 Keychain。"),
            &["取消", "回滚"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(1) {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.service_job(
                        "正在回滚本机快照…",
                        move || {
                            let path = storage.map(Ok).unwrap_or_else(Self::store_path)?;
                            let mut store = ProfileStore::open(&path).map_err(|e| e.to_string())?;
                            backup::restore_local_snapshot(
                                &mut store,
                                &source,
                                &path.with_file_name(backup::snapshot_name()),
                            )?;
                            Ok((
                                store.list().map_err(|e| e.to_string())?,
                                store.groups().map_err(|e| e.to_string())?,
                            ))
                        },
                        |this, (profiles, groups), _, cx| {
                            this.profiles = profiles;
                            // 功能：回滚后同步恢复配置中新出现的分组；时间：2026-11-11；作者：lq。
                            this.groups.set_items(groups, cx);
                            this.services.preview = None;
                            this.status =
                                "本机快照已回滚；活动会话保持原连接，重新连接后生效".into();
                        },
                        window,
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    /// 功能：最终确认后先快照再合并或替换，保留原恢复安全边界；时间：2026-11-11；作者：lq。
    fn confirm_configuration_restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(config) = self.services.preview.clone() else {
            return;
        };
        let storage = self.storage_path.clone();
        let replace = self.services.replace;
        // 功能：最终确认明确本次凭据写入数量，取消不会提前写入 Keychain；时间：2026-11-11；作者：lq。
        let secret_count = config.secrets.len();
        let importing = self.services.backup_mode == 1;
        let detail = format!(
            "{}其中 {secret_count} 个密码将在确认后写入系统凭据库。不会自动连接服务器。",
            if replace {
                "现有连接将被替换；会先创建本机快照。"
            } else {
                "同 ID 连接将更新，新 ID 连接将添加；会先创建本机快照。"
            }
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            if importing {
                "确认导入连接配置？"
            } else {
                "确认恢复连接配置？"
            },
            Some(&detail),
            &["取消", if importing { "导入" } else { "恢复" }],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(1) {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.service_job(
                        if importing {
                            "正在创建快照并导入…"
                        } else {
                            "正在创建快照并恢复…"
                        },
                        move || {
                            let path = storage.map(Ok).unwrap_or_else(Self::store_path)?;
                            let snapshot = path.with_file_name(backup::snapshot_name());
                            let mut store = ProfileStore::open(&path).map_err(|e| e.to_string())?;
                            config.restore(&mut store, &snapshot, replace)?;
                            Ok((
                                store.list().map_err(|e| e.to_string())?,
                                store.groups().map_err(|e| e.to_string())?,
                            ))
                        },
                        move |this, (profiles, groups), _, cx| {
                            this.profiles = profiles;
                            // 功能：导入/恢复后立即显示目录，不需手工重新读取；时间：2026-11-11；作者：lq。
                            this.groups.set_items(groups, cx);
                            this.services.preview = None;
                            this.status = format!(
                                "{}完成，{secret_count} 个密码已写入系统凭据库；操作前快照已保留",
                                if importing { "导入" } else { "恢复" }
                            )
                            .into();
                        },
                        window,
                        cx,
                    );
                });
            }
        })
        .detach();
    }
}
