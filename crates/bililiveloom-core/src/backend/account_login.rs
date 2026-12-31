//! Transient named login operations. Only verified account metadata is durable.
use super::*;
use std::io::Read;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginPhase {
    Starting,
    Waiting,
    Checking,
    SignedIn,
    MissingTool,
    LaunchFailed,
    NoConsole,
    Cancelled,
    TimedOut,
    Exited,
    MissingAccount,
    Invalid,
    RefreshFailed,
    SaveFailed,
    ChangedUid,
}

impl LoginPhase {
    pub fn pending(self) -> bool {
        matches!(self, Self::Starting | Self::Waiting | Self::Checking)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Starting => "正在启动",
            Self::Waiting => "等待登录完成",
            Self::Checking => "正在检查账户",
            Self::SignedIn => "已登录",
            Self::MissingTool => "找不到 biliup，请选择工具",
            Self::LaunchFailed => "无法启动 biliup，请检查工具路径和权限",
            Self::NoConsole => "登录终端不可交互，请检查控制台设置",
            Self::Cancelled => "登录已取消",
            Self::TimedOut => "登录超时，请重试",
            Self::Exited => "登录终端提前关闭或异常退出",
            Self::MissingAccount => "未找到该命名账户，请重新登录",
            Self::Invalid => "登录状态无效，请重新登录",
            Self::RefreshFailed => "无法检查账户，已保留上次结果",
            Self::SaveFailed => "账户信息保存失败，请检查数据目录后重新检查",
            Self::ChangedUid => "别名对应的 UID 已变化。原引用已失效，请分别重新选择账户",
        }
    }
}

#[derive(Clone)]
pub struct AccountLogin {
    pub request_id: String,
    pub alias: String,
    pub phase: LoginPhase,
    pub exit_code: Option<i32>,
    pub tool_version: String,
    previous_uid: Option<u64>,
    cancel: CancelToken,
    deadline: Instant,
}

impl AccountLogin {
    fn check_deadline(&self, backend: &Backend) -> Result<(), LoginPhase> {
        if self.cancel.is_cancelled() || backend.inner.shutting_down.load(Ordering::SeqCst) {
            return Err(LoginPhase::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(LoginPhase::TimedOut);
        }
        Ok(())
    }

    fn update(&mut self, backend: &Backend, phase: LoginPhase) {
        self.phase = phase;
        let mut operations = lock(&backend.inner.account_activity);
        if let Some(current) = operations.logins.get_mut(&self.alias.to_ascii_lowercase()) {
            if current.request_id == self.request_id {
                *current = self.clone();
                drop(operations);
                backend.inner.bump();
            }
        }
    }

    // Read only the machine-readable output of the two offline checks. Never
    // pipe or retain terminal output. Bound stdout and kill only our own child.
    fn query(
        &self,
        backend: &Backend,
        binary: &Path,
        args: Vec<String>,
    ) -> Result<String, LoginPhase> {
        let mut cmd = Command::new(binary);
        crate::process::hide_console(&mut cmd);
        let mut child = cmd
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|_| LoginPhase::RefreshFailed)?;
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        const MAX_BYTES: u64 = 2 * 1024 * 1024;
        let reader = thread::Builder::new()
            .name("account-query".into())
            .spawn(move || {
                let mut body = String::new();
                let result = stdout.take(MAX_BYTES + 1).read_to_string(&mut body);
                let _ = tx.send(
                    result
                        .ok()
                        .filter(|&n| n <= MAX_BYTES as usize)
                        .map(|_| body),
                );
            });
        let result = (|| {
            reader.map_err(|_| LoginPhase::RefreshFailed)?;
            let limit = Instant::now() + Duration::from_secs(12);
            loop {
                self.check_deadline(backend)?;
                if Instant::now() >= limit {
                    return Err(LoginPhase::TimedOut);
                }
                if let Some(status) = child.try_wait().map_err(|_| LoginPhase::RefreshFailed)? {
                    if !status.success() {
                        return Err(LoginPhase::RefreshFailed);
                    }
                    return rx
                        .recv_timeout(Duration::from_secs(1))
                        .ok()
                        .flatten()
                        .ok_or(LoginPhase::RefreshFailed);
                }
                thread::sleep(Duration::from_millis(40));
            }
        })();
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    fn run(
        &mut self,
        backend: &Backend,
        binary: &Path,
        check_only: bool,
    ) -> Result<(), LoginPhase> {
        self.check_deadline(backend)?;
        if !check_only {
            #[cfg(not(windows))]
            return Err(LoginPhase::NoConsole);
            #[cfg(windows)]
            {
                let console =
                    tools::LoginConsole::launch(binary, &self.alias).map_err(|e| {
                        match e.raw_os_error() {
                            Some(2 | 3) => LoginPhase::MissingTool,
                            Some(6 | 233) => LoginPhase::NoConsole,
                            _ => LoginPhase::LaunchFailed,
                        }
                    })?;
                self.update(backend, LoginPhase::Waiting);
                loop {
                    if let Err(reason) = self.check_deadline(backend) {
                        console.stop();
                        return Err(reason);
                    }
                    match console.poll() {
                        Ok(Some(code)) => {
                            self.exit_code = Some(code);
                            if code == -1073741510 {
                                return Err(LoginPhase::Cancelled);
                            }
                            if code != 0 {
                                return Err(LoginPhase::Exited);
                            }
                            break;
                        }
                        Ok(None) => {}
                        Err(_) => {
                            console.stop();
                            return Err(LoginPhase::NoConsole);
                        }
                    }
                }
            }
        }
        self.update(backend, LoginPhase::Checking);
        let _op = loop {
            self.check_deadline(backend)?;
            match backend.inner.accounts_op_lock.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(err)) => break err.into_inner(),
                Err(_) => thread::sleep(Duration::from_millis(50)),
            }
        };
        if tools::resolve(&lock(&backend.inner.settings))
            .biliup
            .as_deref()
            != Some(binary)
        {
            return Err(LoginPhase::RefreshFailed);
        }
        let stdout = self.query(backend, binary, biliup::auth_list_args())?;
        let mut listing =
            biliup::parse_account_listing(&stdout).map_err(|_| LoginPhase::RefreshFailed)?;
        let item = listing
            .items
            .iter_mut()
            .find(|a| a.name == self.alias)
            .ok_or(LoginPhase::MissingAccount)?;
        let status = self.query(backend, binary, biliup::auth_status_args(&self.alias))?;
        let auth = biliup::parse_auth_status(&status, "", &self.alias)
            .map_err(|_| LoginPhase::RefreshFailed)?;
        let valid = auth.logged_in
            && auth.uid == item.uid
            && item.uid.is_some_and(|u| u != 0)
            && !matches!(auth.status.as_str(), "expired" | "invalid" | "missing_file");
        if !valid {
            item.status = "invalid".into();
        }
        self.check_deadline(backend)?;
        let accounts = backend
            .inner
            .save_account_listing(listing)
            .map_err(|_| LoginPhase::SaveFailed)?;
        let saved = accounts
            .iter()
            .find(|a| a.backend_key == self.alias)
            .ok_or(LoginPhase::MissingAccount)?;
        if self.previous_uid.is_some() && self.previous_uid != saved.uid {
            return Err(LoginPhase::ChangedUid);
        }
        if !valid || !saved.is_usable() {
            return Err(LoginPhase::Invalid);
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct AccountActivity {
    logins: HashMap<String, AccountLogin>,
    aliases: HashMap<String, AliasUse>,
    workers: Vec<thread::JoinHandle<()>>,
}

enum AliasUse {
    Uploads(usize),
    Delete,
}

/// Concurrent uploads may share an alias. Logout and login need exclusive
/// access for that alias only. Never hold the registry mutex across a CLI call.
pub(crate) struct AccountLease<'a> {
    inner: &'a Inner,
    alias: String,
}

impl Drop for AccountLease<'_> {
    fn drop(&mut self) {
        let mut registry = lock(&self.inner.account_activity);
        match registry.aliases.get_mut(&self.alias) {
            Some(AliasUse::Uploads(n)) if *n > 1 => *n -= 1,
            _ => {
                registry.aliases.remove(&self.alias);
            }
        }
    }
}

impl Inner {
    pub(crate) fn reserve_account_use(
        &self,
        alias: &str,
        deleting: bool,
    ) -> Result<AccountLease<'_>, String> {
        let alias = alias.trim().to_ascii_lowercase();
        let mut registry = lock(&self.account_activity);
        if registry
            .logins
            .get(&alias)
            .is_some_and(|op| op.phase.pending())
        {
            return Err("账户正在登录或检查，请稍后重试。".into());
        }
        match registry.aliases.get_mut(&alias) {
            Some(AliasUse::Uploads(n)) if !deleting => *n += 1,
            Some(_) => return Err("账户正在用于投稿或删除，请稍后重试。".into()),
            None => {
                registry.aliases.insert(
                    alias.clone(),
                    if deleting {
                        AliasUse::Delete
                    } else {
                        AliasUse::Uploads(1)
                    },
                );
            }
        }
        Ok(AccountLease { inner: self, alias })
    }

    /// Check the exact executable the next operation will invoke. Reject
    /// ambiguous case variants even on a case-insensitive filesystem.
    pub(crate) fn verify_provider_uid(
        &self,
        binary: &Path,
        id: &str,
        alias: &str,
        require_valid: bool,
    ) -> Result<u64, String> {
        let uid = lock(&self.accounts)
            .accounts
            .iter()
            .find(|a| a.id == id && a.backend_key == alias && a.provider == AccountProvider::Biliup)
            .and_then(|a| a.uid)
            .filter(|uid| *uid > 0)
            .ok_or("无法确认原账户 UID，请刷新后重新选择账户。")?;
        let listing =
            biliup::list_accounts(binary).map_err(|_| "无法核对 biliup 账户，请稍后重试。")?;
        let mut matches = listing
            .items
            .iter()
            .filter(|a| a.name.eq_ignore_ascii_case(alias));
        let current = matches
            .next()
            .filter(|a| a.name == alias && a.uid == Some(uid));
        if current.is_none() || matches.next().is_some() {
            return Err("账户别名或 UID 已变化，请刷新后重新选择账户。".into());
        }
        if require_valid
            && !current.is_some_and(|a| matches!(a.status.as_str(), "valid" | "expiring_soon"))
        {
            return Err("投稿账户已失效，请重新登录。".into());
        }
        Ok(uid)
    }
}

impl Backend {
    pub(super) fn stop_account_logins(&self) {
        let workers = {
            let mut registry = lock(&self.inner.account_activity);
            for op in registry.logins.values() {
                op.cancel.cancel();
            }
            std::mem::take(&mut registry.workers)
        };
        // One shared deadline, including the console's bounded termination wait.
        let deadline = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < deadline && workers.iter().any(|worker| !worker.is_finished()) {
            thread::sleep(Duration::from_millis(10));
        }
        for worker in workers {
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }

    pub fn account_logins(&self) -> Vec<AccountLogin> {
        let mut operations = lock(&self.inner.account_activity)
            .logins
            .values()
            .cloned()
            .collect::<Vec<_>>();
        operations.sort_by(|a, b| a.alias.cmp(&b.alias));
        operations
    }

    pub fn account_login_pending(&self, alias: &str) -> bool {
        lock(&self.inner.account_activity)
            .logins
            .get(&alias.to_ascii_lowercase())
            .is_some_and(|op| op.phase.pending())
    }

    pub fn dismiss_account_login(&self, alias: &str) {
        let mut operations = lock(&self.inner.account_activity);
        let key = alias.to_ascii_lowercase();
        if operations
            .logins
            .get(&key)
            .is_some_and(|op| !op.phase.pending())
        {
            operations.logins.remove(&key);
        }
    }

    pub fn cancel_account_login(&self, request_id: &str) {
        if let Some(op) = lock(&self.inner.account_activity)
            .logins
            .values()
            .find(|op| op.request_id == request_id)
        {
            op.cancel.cancel();
        }
    }

    pub(super) fn reserve_account_login(
        &self,
        alias: &str,
        check_only: bool,
    ) -> Result<AccountLogin, String> {
        let alias = biliup::validate_account_name(alias)?;
        if alias.starts_with('-')
            || alias.ends_with('.')
            || crate::recording_credentials::credential_account_name(&alias).is_err()
        {
            return Err("别名不能以连字符开头、以点结尾或使用 Windows 保留名称。".into());
        }
        let previous_uid = lock(&self.inner.accounts)
            .accounts
            .iter()
            .find(|a| a.backend_key.eq_ignore_ascii_case(&alias))
            .and_then(|a| a.uid);
        let tool_version = lock(&self.inner.tools)
            .get("biliup")
            .map(|t| t.version.clone())
            .unwrap_or_default();
        let mut operations = lock(&self.inner.account_activity);
        let key = alias.to_ascii_lowercase();
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return Err("应用正在退出，无法启动登录。".into());
        }
        if operations.aliases.contains_key(&key) {
            return Err("该账户正在用于投稿或删除，请稍后重试。".into());
        }
        if operations
            .logins
            .get(&key)
            .is_some_and(|op| op.phase.pending())
        {
            return Err("该账户正在检查或登录终端尚未关闭。".into());
        }
        let operation = AccountLogin {
            request_id: uuid::Uuid::new_v4().to_string(),
            alias,
            previous_uid,
            tool_version,
            phase: if check_only {
                LoginPhase::Checking
            } else {
                LoginPhase::Starting
            },
            exit_code: None,
            cancel: CancelToken::new(),
            deadline: Instant::now() + Duration::from_secs(300),
        };
        operations.logins.insert(key, operation.clone());
        Ok(operation)
    }

    pub fn launch_account_login(&self, alias: &str) -> Result<String, String> {
        self.start_account_operation(alias, false)
    }

    pub fn recheck_account(&self, alias: &str) -> Result<String, String> {
        self.start_account_operation(alias, true)
    }

    fn start_account_operation(&self, alias: &str, check_only: bool) -> Result<String, String> {
        self.timed_account_operation(alias, check_only, Duration::from_secs(300))
    }

    pub(super) fn timed_account_operation(
        &self,
        alias: &str,
        check_only: bool,
        timeout: Duration,
    ) -> Result<String, String> {
        let mut operation = self.reserve_account_login(alias, check_only)?;
        operation.deadline = Instant::now() + timeout;
        let Some(binary) = self.resolved_tools().biliup else {
            operation.update(self, LoginPhase::MissingTool);
            return Err(LoginPhase::MissingTool.label().into());
        };
        let mut worker = operation.clone();
        let backend = self.clone();
        self.inner.bump();
        let mut registry = lock(&self.inner.account_activity);
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            drop(registry);
            operation.update(self, LoginPhase::Cancelled);
            return Err(LoginPhase::Cancelled.label().into());
        }
        registry.workers.retain(|worker| !worker.is_finished());
        let spawned = thread::Builder::new()
            .name("account-login".into())
            .spawn(move || {
                let phase = worker
                    .run(&backend, &binary, check_only)
                    .err()
                    .unwrap_or(LoginPhase::SignedIn);
                worker.update(&backend, phase);
            });
        if let Ok(handle) = spawned {
            registry.workers.push(handle);
        } else {
            drop(registry);
            operation.update(self, LoginPhase::LaunchFailed);
            return Err(LoginPhase::LaunchFailed.label().into());
        }
        Ok(operation.request_id)
    }
}
