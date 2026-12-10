//! 功能：远程文件的新建、重命名、权限修改与删除确认；时间：2026-12-10；作者：lq。

use super::*;
use gpui_kit::component::{
    WindowExt,
    dialog::{Confirm, DialogAction, DialogClose, DialogFooter},
    menu::PopupMenu,
};
use std::{cell::RefCell, path::Component, rc::Rc};

/// 功能：输入弹窗按操作区分标题、初始值和输入规则；时间：2026-12-10；作者：lq。
#[derive(Clone)]
pub(super) enum RemoteFileEdit {
    NewDirectory,
    NewFile,
    Rename(sftp::Entry),
    Permissions(sftp::Entry),
}

impl RemoteFileEdit {
    /// 功能：生成菜单和弹窗共用的操作名称；时间：2026-12-10；作者：lq。
    fn title(&self) -> &'static str {
        match self {
            Self::NewDirectory => "新建目录",
            Self::NewFile => "新建文件",
            Self::Rename(_) => "重命名",
            Self::Permissions(_) => "修改权限",
        }
    }

    /// 功能：提交前校验输入并固定远程路径；时间：2026-12-10；作者：lq。
    fn prepare(&self, directory: &Path, value: &str) -> Result<RemoteFileChange, &'static str> {
        Ok(match self {
            Self::NewDirectory => RemoteFileChange::NewDirectory(remote_child(directory, value)?),
            Self::NewFile => RemoteFileChange::NewFile(remote_child(directory, value)?),
            Self::Rename(entry) => {
                RemoteFileChange::Rename(entry.path.clone(), remote_child(directory, value)?)
            }
            Self::Permissions(entry) => {
                let mode = u32::from_str_radix(value.trim(), 8)
                    .ok()
                    .filter(|mode| *mode <= 0o7777)
                    .ok_or("请输入 0000–7777 范围内的八进制权限，例如 0644")?;
                RemoteFileChange::Permissions(entry.path.clone(), mode)
            }
        })
    }
}

/// 功能：后台任务持有已确认的完整操作参数；时间：2026-12-10；作者：lq。
enum RemoteFileChange {
    NewDirectory(PathBuf),
    NewFile(PathBuf),
    Rename(PathBuf, PathBuf),
    Permissions(PathBuf, u32),
    Remove(PathBuf),
}

/// 功能：允许文件名后缀、中文和普通空格，拒绝路径和非法名称；时间：2026-12-10；作者：lq。
fn remote_child(directory: &Path, name: &str) -> Result<PathBuf, &'static str> {
    if name.trim().is_empty() {
        return Err("请输入名称");
    }
    if name.contains(['/', '\\'])
        || name.contains(char::is_control)
        || !matches!(
            Path::new(name).components().next(),
            Some(Component::Normal(_))
        )
    {
        return Err("请输入单个名称，名称中不能包含路径分隔符或控制字符");
    }
    Ok(directory.join(name))
}

impl ServerWorkspace {
    /// 功能：在文件项和列表空白区域共用新建菜单，创建位置为当前远程目录；时间：2026-12-10；作者：lq。
    pub(super) fn remote_create_menu(
        mut menu: PopupMenu,
        view: &Entity<Self>,
        cx: &App,
    ) -> PopupMenu {
        let services = &view.read(cx).services;
        let directory = services.files.remote.destination();
        let disabled = services.busy || services.sftp.is_none() || !directory.has_root();
        for edit in [RemoteFileEdit::NewDirectory, RemoteFileEdit::NewFile] {
            let view = view.downgrade();
            let directory = directory.clone();
            menu = menu.item(
                PopupMenuItem::new(format!("{}…", edit.title()))
                    .disabled(disabled)
                    .on_click(move |_, window, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.open_remote_file_edit(edit.clone(), directory.clone(), window, cx);
                        });
                    }),
            );
        }
        menu
    }

    /// 功能：打开独立输入弹窗，重命名预填并选中原名，输入有误时保留弹窗；时间：2026-12-10；作者：lq。
    pub(super) fn open_remote_file_edit(
        &mut self,
        edit: RemoteFileEdit,
        directory: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.services.busy || self.services.sftp.is_none() {
            return;
        }
        let (initial, placeholder) = match &edit {
            RemoteFileEdit::NewDirectory => (String::new(), "目录名称"),
            RemoteFileEdit::NewFile => (String::new(), "例如：notes.txt"),
            RemoteFileEdit::Rename(entry) => (entry.name.clone(), "新名称"),
            RemoteFileEdit::Permissions(entry) => {
                (format!("{:04o}", entry.permissions & 0o7777), "例如：0644")
            }
        };
        let scope = match &edit {
            RemoteFileEdit::Permissions(entry) => &entry.path,
            _ => &directory,
        }
        .display()
        .to_string();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial)
                .placeholder(placeholder)
        });
        let error = Rc::new(RefCell::new(None::<&'static str>));
        let subscription = cx.subscribe_in(&input, window, {
            let error = error.clone();
            move |_, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change if error.borrow_mut().take().is_some() => window.refresh(),
                InputEvent::PressEnter { .. } => {
                    let focus = input.read(cx).focus_handle(cx);
                    window.defer(cx, move |window, cx| {
                        if focus.is_focused(window) {
                            window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
                        }
                    });
                }
                _ => {}
            }
        });
        let view = cx.entity().downgrade();
        window.open_dialog(cx, {
            let input = input.clone();
            move |dialog, _, cx| {
                let _subscription = &subscription;
                let submit_input = input.clone();
                let submit_error = error.clone();
                let view = view.clone();
                let edit = edit.clone();
                let directory = directory.clone();
                let title = edit.title();
                dialog
                    .title(title)
                    .w(px(420.))
                    .overlay_closable(false)
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(scope.clone()),
                            )
                            .child(Input::new(&input).aria_label(title))
                            .when_some(*error.borrow(), |body, message| {
                                body.child(
                                    div().text_xs().text_color(cx.theme().danger).child(message),
                                )
                            }),
                    )
                    .footer(
                        DialogFooter::new()
                            .child(
                                DialogClose::new().child(
                                    Button::new("cancel-remote-file-edit")
                                        .outline()
                                        .label("取消"),
                                ),
                            )
                            .child(
                                DialogAction::new().child(
                                    Button::new("submit-remote-file-edit")
                                        .primary()
                                        .label(title),
                                ),
                            ),
                    )
                    .on_ok(move |_, window, cx| {
                        let change =
                            edit.prepare(&directory, submit_input.read(cx).value().as_str());
                        let result = change.and_then(|change| {
                            view.update(cx, |this, cx| {
                                this.run_remote_file_change(directory.clone(), change, window, cx)
                            })
                            .unwrap_or(Ok(()))
                        });
                        if let Err(message) = result {
                            *submit_error.borrow_mut() = Some(message);
                            window.refresh();
                            return false;
                        }
                        true
                    })
            }
        });
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
    }

    /// 功能：删除弹窗持有命中路径，确认后只删除单个文件或空目录；时间：2026-12-10；作者：lq。
    pub(super) fn confirm_remote_remove(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(directory) = path.parent().map(Path::to_path_buf) else {
            return;
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            "删除远程选中项？",
            Some(&path.display().to_string()),
            &["取消", "删除"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(1) {
                let _ = this.update_in(cx, |this, window, cx| {
                    if let Err(message) = this.run_remote_file_change(
                        directory,
                        RemoteFileChange::Remove(path),
                        window,
                        cx,
                    ) {
                        this.status = message.into();
                        this.error = true;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// 功能：在 SFTP 后台任务中执行变更并刷新实际受影响的目录；时间：2026-12-10；作者：lq。
    fn run_remote_file_change(
        &mut self,
        directory: PathBuf,
        change: RemoteFileChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        if matches!(&change, RemoteFileChange::Rename(from, to) if from == to) {
            return Ok(());
        }
        if self.services.busy {
            return Err("SFTP 正忙，请等待当前操作完成");
        }
        let client = self.services.sftp.clone().ok_or("SFTP 未连接")?;
        self.service_job(
            "正在操作远程文件…",
            move || {
                let client = client.lock().map_err(|_| "SFTP 状态异常")?;
                match change {
                    RemoteFileChange::NewDirectory(path) => client.mkdir(&path),
                    RemoteFileChange::NewFile(path) => client.create_file(&path),
                    RemoteFileChange::Rename(from, to) => client.rename(&from, &to),
                    RemoteFileChange::Permissions(path, mode) => client.chmod(&path, mode),
                    RemoteFileChange::Remove(path) => client.remove(&path),
                }
            },
            move |this, _, window, cx| {
                this.status = "文件操作成功".into();
                this.load_directory(FileSide::Remote, directory, window, cx);
            },
            window,
            cx,
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::remote_child;
    use std::path::Path;

    /// 功能：名称校验保留文件后缀和空格，并拒绝跨目录输入；时间：2026-12-10；作者：lq。
    #[test]
    fn remote_name_keeps_suffix_and_stays_in_parent() {
        let directory = Path::new("/tmp/example");
        for name in ["说明 v2.txt", ".env", "app.config.json"] {
            assert_eq!(remote_child(directory, name), Ok(directory.join(name)));
        }
        for name in ["", "  ", ".", "..", "a/b.txt", "a\\b.txt", "a\nb.txt"] {
            assert!(remote_child(directory, name).is_err(), "{name:?}");
        }
    }
}
