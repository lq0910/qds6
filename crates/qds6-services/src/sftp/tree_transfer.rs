//! 功能：有界目录传输，上传支持合并与同名文件原子覆盖，下载保持排他发布；时间：2026-11-16；作者：lq。
use super::*;

/// 功能：先验证整棵源树，再开始创建目标，限制层级和节点总数；时间：2026-11-11；作者：lq。
#[derive(Default)]
struct Plan {
    directories: Vec<PathBuf>,
    files: Vec<PathBuf>,
    bytes: u64,
}
impl Plan {
    /// 功能：规划上限避免超大树耗尽内存或递归栈；时间：2026-11-11；作者：lq。
    fn check(&self, depth: usize, progress: &Transfer) -> Result<(), String> {
        progress.check()?;
        if depth > 64 || self.directories.len() + self.files.len() >= 10000 {
            return Err("文件夹超过 64 层或 10000 项，请分批传输".into());
        }
        Ok(())
    }
    /// 功能：累计总大小时检测溢出；时间：2026-11-11；作者：lq。
    fn file(&mut self, relative: &Path, bytes: u64) -> Result<(), String> {
        self.bytes = self.bytes.checked_add(bytes).ok_or("传输总大小超出范围")?;
        self.files.push(relative.into());
        Ok(())
    }
    /// 功能：只允许路径分量形式的 UTF-8 文件名，防止服务端目录项越界；时间：2026-11-11；作者：lq。
    fn child(relative: &Path, name: &str) -> Result<PathBuf, String> {
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
            return Err("文件名不能安全传输".into());
        }
        Ok(relative.join(name))
    }
    /// 功能：本地预检拒绝链接和设备等非常规类型；时间：2026-11-11；作者：lq。
    fn local(
        &mut self,
        root: &Path,
        relative: &Path,
        depth: usize,
        progress: &Transfer,
    ) -> Result<(), String> {
        self.check(depth, progress)?;
        let path = if relative.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(relative)
        };
        let metadata = std::fs::symlink_metadata(&path).map_err(|_| "无法读取本地源属性")?;
        if metadata.is_file() {
            self.file(relative, metadata.len())
        } else if metadata.is_dir() {
            self.directories.push(relative.into());
            for entry in std::fs::read_dir(&path).map_err(|_| "无法读取本地文件夹")? {
                let entry = entry.map_err(|_| "读取本地文件夹失败")?;
                let name = entry.file_name();
                let name = name.to_str().ok_or("源含非 UTF-8 文件名")?;
                self.local(root, &Self::child(relative, name)?, depth + 1, progress)?;
            }
            Ok(())
        } else {
            Err("源文件夹含符号链接或非常规文件，请单独处理".into())
        }
    }
    /// 功能：远程规划使用 lstat，不进入链接目录；时间：2026-11-11；作者：lq。
    fn remote(
        &mut self,
        client: &Client,
        root: &Path,
        relative: &Path,
        depth: usize,
        progress: &Transfer,
    ) -> Result<(), String> {
        self.check(depth, progress)?;
        let path = if relative.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(relative)
        };
        let metadata = client.sftp.lstat(&path).map_err(|_| "无法读取远程源属性")?;
        if metadata.is_file() {
            self.file(relative, metadata.size.unwrap_or(0))
        } else if metadata.is_dir() {
            self.directories.push(relative.into());
            for entry in client.list(&path)? {
                self.remote(
                    client,
                    root,
                    &Self::child(relative, &entry.name)?,
                    depth + 1,
                    progress,
                )?;
            }
            Ok(())
        } else {
            Err("源文件夹含符号链接或非常规文件，请单独处理".into())
        }
    }
}

impl Client {
    /// 功能：上传目录按 0755 请求创建，由服务端 umask 收紧，允许其他账号按权限穿越；时间：2026-11-26；作者：lq。
    fn mkdir_for_upload(&self, path: &Path) -> Result<(), String> {
        self.sftp
            .mkdir(path, 0o755)
            .map_err(|_| format!("创建远程上传目录失败：{}", path.display()))
    }

    /// 功能：已有文件夹合并上传，保留远端独有内容；新文件夹暂存完成后发布；时间：2026-11-16；作者：lq。
    pub fn upload_path(
        &self,
        local: &Path,
        remote: &Path,
        progress: &Transfer,
    ) -> Result<(), String> {
        let mut plan = Plan::default();
        plan.local(local, Path::new(""), 0, progress)?;
        if plan.directories.is_empty() {
            return self.upload(local, remote, progress);
        }
        progress.total.store(plan.bytes, Ordering::Relaxed);
        progress.completed.store(0, Ordering::Relaxed);
        if let Some(stat) = self.upload_target(remote)? {
            if !stat.is_dir() {
                return Err("上传文件夹与目标类型冲突；目标不是普通目录".into());
            }
            return self.merge_upload(local, remote, &plan, progress);
        }
        // 功能：目标已被移动或删除时保留检查点，交由用户按新路径重传；时间：2026-11-27；作者：lq。
        if !progress
            .published
            .lock()
            .map_err(|_| "传输检查点不可用")?
            .is_empty()
        {
            return Err("上次合并的目标目录已不存在，请核对后重新发起上传".into());
        }
        let temporary = temporary_path(remote)?;
        self.mkdir_for_upload(&temporary)?;
        let result = (|| {
            for directory in plan.directories.iter().skip(1) {
                progress.check()?;
                self.mkdir_for_upload(&temporary.join(directory))?;
            }
            for file in &plan.files {
                // 功能：新目录已整体暂存，子文件排他写入，无需逐个检查目标或二次重命名；时间：2026-12-07；作者：lq。
                progress.check()?;
                let (mut input, length) = upload_source(&local.join(file))?;
                self.write_upload(&mut input, length, &temporary.join(file), 0o644, progress)?
                    .close()
                    .map_err(|_| "远程关闭失败")?;
            }
            progress.check()?;
            self.rename(&temporary, remote)
        })();
        if let Err(error) = result {
            // 功能：仅清理本次 UUID 暂存树，绝不删除原有同名目标；时间：2026-11-11；作者：lq。
            for file in plan.files.iter().rev() {
                if self
                    .sftp
                    .unlink(&temporary.join(file))
                    .is_err_and(|e| ssh::connection_lost(&e))
                {
                    return Err(format!(
                        "{error}；连接已中断，暂存目录可能需要清理：{}",
                        temporary.display()
                    ));
                }
            }
            for directory in plan.directories.iter().rev() {
                if self
                    .sftp
                    .rmdir(&temporary.join(directory))
                    .is_err_and(|e| ssh::connection_lost(&e))
                {
                    return Err(format!(
                        "{error}；连接已中断，暂存目录可能需要清理：{}",
                        temporary.display()
                    ));
                }
            }
            return Err(if self.sftp.lstat(&temporary).is_ok() {
                format!("{error}；暂存目录清理失败：{}", temporary.display())
            } else {
                error
            });
        }
        Ok(())
    }

    /// 功能：先预检整棵目标树的类型，再逐文件原子覆盖，失败不回删已完成文件；时间：2026-11-16；作者：lq。
    fn merge_upload(
        &self,
        local: &Path,
        remote: &Path,
        plan: &Plan,
        progress: &Transfer,
    ) -> Result<(), String> {
        for directory in &plan.directories {
            progress.check()?;
            if self
                .upload_target(&remote.join(directory))?
                .is_some_and(|stat| !stat.is_dir())
            {
                return Err(format!(
                    "上传目录与文件或链接冲突：{}",
                    remote.join(directory).display()
                ));
            }
        }
        for file in &plan.files {
            progress.check()?;
            self.upload_file_target(&remote.join(file))?;
        }
        let result = (|| {
            for directory in plan.directories.iter().skip(1) {
                progress.check()?;
                let path = remote.join(directory);
                match self.upload_target(&path)? {
                    Some(stat) if stat.is_dir() => {}
                    Some(_) => return Err(format!("上传目录类型已变化：{}", path.display())),
                    None => self.mkdir_for_upload(&path)?,
                }
            }
            // 功能：同一目录批次只协商一次原子重命名子通道；时间：2026-12-07；作者：lq。
            let mut rename = None;
            for file in &plan.files {
                progress.check()?;
                let source = local.join(file);
                let target = remote.join(file);
                let published = progress
                    .published
                    .lock()
                    .map_err(|_| "传输检查点不可用")?
                    .contains(file);
                if published {
                    if self
                        .upload_target(&target)?
                        .is_none_or(|stat| !stat.is_file())
                    {
                        return Err(format!(
                            "已完成目标已变化，请核对后重新上传：{}",
                            target.display()
                        ));
                    }
                    let bytes = std::fs::symlink_metadata(&source)
                        .map_err(|_| "无法重新读取已完成源文件")?
                        .len();
                    progress.completed.fetch_add(bytes, Ordering::Relaxed);
                    continue;
                }
                self.upload_file(&source, &target, progress, false, &mut rename)?;
                progress
                    .published
                    .lock()
                    .map_err(|_| "传输检查点不可用")?
                    .insert(file.clone());
            }
            Ok(())
        })();
        result.map_err(|error: String| format!("{error}；目录合并已完成的文件保留，可重新上传继续"))
    }

    /// 功能：目录下载排他创建根目录，失败清理本次目标，保留已有同名内容；时间：2026-11-11；作者：lq。
    pub fn download_path(
        &self,
        remote: &Path,
        local: &Path,
        progress: &Transfer,
    ) -> Result<(), String> {
        let mut plan = Plan::default();
        plan.remote(self, remote, Path::new(""), 0, progress)?;
        if plan.directories.is_empty() {
            return self.download(remote, local, progress);
        }
        progress.total.store(plan.bytes, Ordering::Relaxed);
        progress.completed.store(0, Ordering::Relaxed);
        std::fs::create_dir(local).map_err(|_| "无法创建本地目标；目标可能已存在")?;
        // 功能：只记录和清理本次实际创建的项，保留并发写入的其他内容；时间：2026-11-11；作者：lq。
        let mut created_directories = vec![local.to_path_buf()];
        let mut created_files = Vec::new();
        let result = (|| {
            for directory in plan.directories.iter().skip(1) {
                progress.check()?;
                let directory = local.join(directory);
                std::fs::create_dir(&directory).map_err(|_| "无法创建本地子目录")?;
                created_directories.push(directory);
            }
            for file in &plan.files {
                self.download_file(&remote.join(file), &local.join(file), progress, false)?;
                created_files.push(local.join(file));
            }
            progress.check()
        })();
        if let Err(error) = result {
            for file in created_files.iter().rev() {
                let _ = std::fs::remove_file(file);
            }
            for directory in created_directories.iter().rev() {
                let _ = std::fs::remove_dir(directory);
            }
            return Err(if local.try_exists().unwrap_or(true) {
                format!("{error}；未完成目录清理失败：{}", local.display())
            } else {
                error
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 功能：验证层级、空目录、总大小、取消和不跟随符号链接的真实规划；时间：2026-11-11；作者：lq。
    #[test]
    fn local_tree_plan_is_bounded_and_cancellable() {
        let root = std::env::temp_dir().join(format!("qds6-plan-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("nested/empty")).unwrap();
        std::fs::write(root.join("nested/中文.txt"), b"1234").unwrap();
        let progress = Transfer::default();
        let mut plan = Plan::default();
        plan.local(&root, Path::new(""), 0, &progress).unwrap();
        assert_eq!(plan.bytes, 4);
        assert_eq!(plan.directories.len(), 3);
        assert_eq!(plan.files.len(), 1);
        // 功能：单文件根不能追加空分量变成带尾斜杠的目录路径；时间：2026-11-11；作者：lq。
        let mut single = Plan::default();
        single
            .local(&root.join("nested/中文.txt"), Path::new(""), 0, &progress)
            .unwrap();
        assert_eq!(single.bytes, 4);
        assert!(single.directories.is_empty());
        assert!(plan.check(65, &progress).is_err());
        assert!(Plan::child(Path::new(""), "../outside").is_err());
        progress.cancel.store(true, Ordering::Relaxed);
        assert!(
            Plan::default()
                .local(&root, Path::new(""), 0, &progress)
                .is_err()
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("nested"), root.join("link")).unwrap();
            assert!(
                Plan::default()
                    .local(&root, Path::new(""), 0, &Transfer::default())
                    .is_err()
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
