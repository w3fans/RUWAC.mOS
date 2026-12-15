//! Shared local coding-agent process and attachment guards.
use std::{
    fs,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
fn invalid(message: &str) -> io::Error {
    io::Error::other(message)
}
/// A coding agent recognized in the terminal foreground.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Codex,
    Claude,
    Kimi,
}
impl Agent {
    pub fn name(self) -> &'static str {
        match self {
            Agent::Codex => "codex",
            Agent::Claude => "claude",
            Agent::Kimi => "kimi",
        }
    }
}
/// Codex is its own `codex` executable. Claude Code is either the native
/// binary (`claude`, or `.../claude/versions/<version>`), the npm package's
/// native binary (`.../@anthropic-ai/claude-code*/.../claude.exe`, also on
/// Linux), or the npm package run by Node/Bun.
fn native_agent(executable: &Path) -> Option<Agent> {
    let name = executable.file_name()?.to_str()?;
    if matches!(name, "codex" | "codex-aarch64-apple-darwin" | "codex-x86_64-apple-darwin") {
        return Some(Agent::Codex);
    }
    if matches!(name, "kimi" | "kimi-code") {
        return Some(Agent::Kimi);
    }
    let parent = executable.parent();
    let npm_native = name == "claude.exe"
        && executable.ancestors().any(|dir| {
            dir.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("claude-code"))
                && dir
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|n| n == "@anthropic-ai")
        });
    if matches!(name, "claude" | "claude-code")
        || npm_native
        || (parent
            .and_then(Path::file_name)
            .is_some_and(|n| n == "versions")
            && parent
                .and_then(Path::parent)
                .and_then(Path::file_name)
                .is_some_and(|n| n == "claude"))
    {
        return Some(Agent::Claude);
    }
    None
}

#[cfg(target_os = "linux")]
fn agent_of(root: &str) -> Option<Agent> {
    let exe = fs::read_link(format!("{root}/exe")).ok()?;
    if let Some(agent) = native_agent(&exe) {
        return Some(agent);
    }
    let name = exe.file_name()?.to_str()?;
    if matches!(name, "node" | "bun") || name.starts_with("python") {
        let mut cmdline = Vec::new();
        fs::File::open(format!("{root}/cmdline"))
            .ok()?
            .take(4096)
            .read_to_end(&mut cmdline)
            .ok()?;
        let mut args = cmdline.split(|b| *b == 0);
        if name.starts_with("python") {
            if args
                .nth(1)
                .and_then(|arg| std::str::from_utf8(arg).ok())
                .is_some_and(|script| Path::new(script).file_name().is_some_and(|n| n == "kimi"))
            {
                return Some(Agent::Kimi);
            }
        } else {
            if kimi_node_title(&cmdline, || fs::read_to_string(format!("{root}/comm")))
                || args
                    .clone()
                    .nth(1)
                    .and_then(|arg| std::str::from_utf8(arg).ok())
                    .is_some_and(|script| kimi_node_entry(root, Path::new(script)))
            {
                return Some(Agent::Kimi);
            }
            if args.any(|arg| arg.windows(26).any(|w| w == b"@anthropic-ai/claude-code/")) {
                return Some(Agent::Claude);
            }
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn kimi_node_title(cmdline: &[u8], task_name: impl FnOnce() -> io::Result<String>) -> bool {
    // Kimi Code's Node entry point rewrites argv and the task name at startup.
    cmdline.starts_with(b"kimi-code\0\0")
        && task_name().is_ok_and(|comm| comm.trim_end() == "kimi-code")
}

#[cfg(target_os = "linux")]
fn kimi_node_entry(proc_dir: &str, script: &Path) -> bool {
    let entry = Path::new("@moonshot-ai/kimi-code/dist/main.mjs");
    if script.ends_with(entry) {
        return true;
    }
    let script_path = match script.strip_prefix("/") {
        Ok(relative) => Path::new(proc_dir).join("root").join(relative),
        Err(_) => Path::new(proc_dir).join("cwd").join(script),
    };
    fs::canonicalize(script_path).is_ok_and(|path| path.ends_with(entry))
}

#[cfg(target_os = "linux")]
fn agent_in_group(pid: u32, group: i32, depth: usize, budget: &mut usize) -> Option<(Agent, u32)> {
    if depth > 4 || *budget == 0 {
        return None;
    }
    *budget -= 1;
    let root = format!("/proc/{pid}");
    if fs::metadata(&root).map_or(true, |m| m.uid() != unsafe { libc::geteuid() }) {
        return None;
    }
    let stat = fs::read_to_string(format!("{root}/stat")).ok()?;
    let (_, tail) = stat.rsplit_once(')')?;
    let fields: Vec<_> = tail.split_whitespace().collect();
    if fields.get(2).and_then(|v| v.parse::<i32>().ok()) != Some(group) {
        return None;
    }
    if let Some(agent) = agent_of(&root) {
        return Some((agent, pid));
    }
    fs::read_to_string(format!("{root}/task/{pid}/children"))
        .unwrap_or_default()
        .split_whitespace()
        .take(32)
        .filter_map(|s| s.parse().ok())
        .find_map(|child| agent_in_group(child, group, depth + 1, budget))
}
#[cfg(target_os = "macos")]
fn agent_in_group(pid: u32, group: i32, depth: usize, budget: &mut usize) -> Option<(Agent, u32)> {
    use crate::platform::mac;
    if depth > 4 || *budget == 0 { return None; }
    *budget -= 1;
    let process = mac::process(pid)?;
    if process.group != group as u32 { return None; }
    let executable = mac::executable(pid);
    native_agent(executable.as_deref().unwrap_or_else(|| Path::new(&process.command)))
        .map(|agent| (agent, pid))
        .or_else(|| {
        mac::children(pid)
            .into_iter()
            .find_map(|child| agent_in_group(child, group, depth + 1, budget))
    })
}
/// The coding agent and its process ID within this foreground group.
pub fn foreground_provider_process(foreground: u32) -> Option<(Agent, u32)> {
    (foreground != 0)
        .then(|| agent_in_group(foreground, foreground as i32, 0, &mut 64))
        .flatten()
}

/// The coding agent in this foreground process group, if any.
pub fn foreground_provider(foreground: u32) -> Option<Agent> {
    foreground_provider_process(foreground).map(|(agent, _)| agent)
}

/// The foreground agent that supports the existing literal PNG-path adapter.
pub fn foreground_agent(foreground: u32) -> Option<Agent> {
    foreground_provider(foreground).filter(|agent| *agent != Agent::Kimi)
}

pub fn validate_file(path: &str) -> io::Result<()> {
    open_image(path).map(|_| ())
}

/// Pin the validated inode so a clipboard worker does not reopen a path.
pub fn open_image(path: &str) -> io::Result<fs::File> {
    use std::io::Seek;
    // A short literal path is essential: never send shell syntax, newlines or large-paste text.
    if !Path::new(&path).is_absolute()
        || path.len() > 512
        || !path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "attachment requires a short absolute plain PNG path",
        ));
    }
    let parent = Path::new(&path)
        .parent()
        .ok_or_else(|| invalid("staging parent missing"))?;
    let parent_meta =
        fs::symlink_metadata(parent).map_err(|_| invalid("staging parent unavailable"))?;
    if !parent_meta.is_dir()
        || parent_meta.uid() != unsafe { libc::geteuid() }
        || parent_meta.mode() & 0o777 != 0o700
    {
        return Err(invalid("staging parent must be owned and 0700"));
    }
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| invalid("staged PNG unavailable"))?;
    let m = file
        .metadata()
        .map_err(|_| invalid("staged PNG unavailable"))?;
    if !m.is_file()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o777 != 0o600
        || m.nlink() != 1
        || m.len() > 64 * 1024 * 1024
    {
        return Err(invalid(
            "PNG must be an owned 0600 regular file within the cap",
        ));
    }
    let mut signature = [0; 8];
    (&file)
        .read_exact(&mut signature)
        .map_err(|_| invalid("PNG signature missing"))?;
    if signature != *b"\x89PNG\r\n\x1a\n" {
        return Err(invalid("PNG signature rejected"));
    }

    file.rewind()?;
    Ok(file)
}
pub fn validate_process(foreground: u32) -> io::Result<Agent> {
    foreground_agent(foreground)
        .ok_or_else(|| invalid("live same-user Codex or Claude Code foreground required"))
}
pub fn validate(path: &str, foreground: u32) -> io::Result<Agent> {
    validate_file(path)?;
    validate_process(foreground)
}
/// Codex can paint its empty composer before model/image capabilities load.
pub fn model_ready(screen: &str) -> bool {
    screen
        .lines()
        .rev()
        .take_while(|line| !line.trim_start().starts_with('›'))
        .any(codex_footer)
}

fn codex_footer(line: &str) -> bool {
    let content = line.trim_start();
    if content.starts_with("GPT-") || content.contains("context left") {
        return true;
    }
    let Some((status, _)) = content.split_once(" · ") else {
        return false;
    };
    let Some(model) = status.split_ascii_whitespace().next() else {
        return false;
    };
    model.strip_prefix("gpt-").is_some_and(|version| {
        version.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
    })
}
/// Claude Code's input footer appears once its composer accepts input. With a
/// permission mode active and background work listed, the footer can shorten to
/// just the mode line ("⏵⏵ auto mode on · 1 shell", "⏸ plan mode on").
fn claude_ready(screen: &str) -> bool {
    screen.contains("shift+tab to cycle")
        || screen.contains("? for shortcuts")
        || screen.lines().any(|line| {
            let line = line.trim_start();
            (line.starts_with("⏵⏵ ") || line.starts_with("⏸ "))
                && line
                    .split(" · ")
                    .next()
                    .is_some_and(|mode| mode.ends_with(" on"))
        })
}
/// Kimi Code's full-screen composer displays a boxed draft immediately above
/// its context meter. Restrict acknowledgments to this draft, since history or
/// model output may also contain text rendered as an image marker.
pub fn kimi_draft_image(screen: &str) -> Option<u64> {
    let lines: Vec<_> = screen.lines().collect();
    let bottom = lines
        .iter()
        .rposition(|line| line.trim().starts_with('╰') && line.trim().ends_with('╯'))?;
    if !lines[bottom + 1..]
        .iter()
        .any(|line| line.trim_start().starts_with("context:"))
    {
        return None;
    }
    let top = lines[..bottom]
        .iter()
        .rposition(|line| line.trim().starts_with('╭') && line.trim().ends_with('╮'))?;
    let draft = lines.get(top + 1..bottom)?;
    if !draft.first()?.trim_start().starts_with("│ >") {
        return None;
    }
    let highest = draft
        .iter()
        .flat_map(|line| line.split("[image #").skip(1))
        .filter_map(|marker| {
            let (index, dimensions) = marker.split_once(" (")?;
            let (width, height) = dimensions.split_once(")]")?.0.split_once('×')?;
            if width.parse::<u32>().ok()? == 0 || height.parse::<u32>().ok()? == 0 {
                return None;
            }
            index.parse().ok()
        })
        .max()
        .unwrap_or(0);
    Some(highest)
}

pub fn ready(agent: Agent, screen: &str) -> bool {
    match agent {
        Agent::Codex => model_ready(screen),
        Agent::Claude => claude_ready(screen),
        Agent::Kimi => false,
    }
}
pub fn highest_image(screen: &str) -> u64 {
    // Only the current composer counts: old turns and model output are not attachment receipts.
    let lines: Vec<_> = screen.lines().collect();
    // Codex marks its composer with '›', Claude Code with '❯'.
    let prompt = |line: &str| line.trim_start().starts_with(['›', '❯']);
    let Some(start) = lines.iter().rposition(|line| prompt(line)) else {
        return 0;
    };
    let composer = lines[start..]
        .iter()
        .take_while(|line| prompt(line) || !(codex_footer(line) || claude_ready(line)))
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    composer
        .split("[Image #")
        .skip(1)
        .filter_map(|s| s.split_once(']').and_then(|(n, _)| n.parse::<u64>().ok()))
        .max()
        .unwrap_or(0)
}
#[cfg(any(test, feature = "test-support"))]
pub fn test_sleep() -> &'static str {
    if cfg!(target_os = "macos") { "/bin/sleep" } else { "/usr/bin/sleep" }
}

/// Copied test executables can transiently return ETXTBSY during parallel test
/// process creation. Retry only that kernel error, with an absolute deadline.
/// This helper is never compiled into production process launching.
#[cfg(any(test, feature = "test-support"))]
pub fn spawn_test_command(command: &mut std::process::Command) -> io::Result<std::process::Child> {
    retry_test_spawn(
        || command.spawn(),
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
}

#[cfg(any(test, feature = "test-support"))]
fn retry_test_spawn<T>(
    mut spawn: impl FnMut() -> io::Result<T>,
    deadline: std::time::Instant,
) -> io::Result<T> {
    loop {
        match spawn() {
            Err(e)
                if e.raw_os_error() == Some(libc::ETXTBSY)
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(
                    std::time::Duration::from_millis(10)
                        .min(deadline.saturating_duration_since(std::time::Instant::now())),
                );
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_kimi_draft_image_can_acknowledge_attachment() {
        let header = " previous response [image #88 (128×128)]\n \n";
        let footer = "\n ╰────────────────────────╯\n fixture-image  ~\n              context: 0% (0/62.5k)\n";
        let draft =
            |line: &str| format!("{header} ╭────────────────────────╮\n │ > {line} │{footer}");
        assert_eq!(kimi_draft_image(&draft("")), Some(0));
        assert_eq!(kimi_draft_image(&draft("[image #1 (16×12)]")), Some(1));
        assert_eq!(kimi_draft_image(&draft("[image #4 (0×12)]")), Some(0));
        assert_eq!(kimi_draft_image(&draft("[image #4 (16x12)]")), Some(0));
        assert_eq!(kimi_draft_image("an answer [image #1 (16×12)]"), None);
    }

    #[test]
    fn history_and_model_output_cannot_acknowledge_a_draft() {
        assert_eq!(
            highest_image(
                "› [Image #9] old turn\n• [Image #40] model output\n› New draft\nGPT-6.1-Sol"
            ),
            0
        );
        assert_eq!(
            highest_image("› [Image #9] old turn\n  › [Image #1] new draft\nGPT-6.1-Sol"),
            1
        );
        assert_eq!(highest_image("› [Image #1] Explain GPT-5\nGPT-6.1-Sol"), 1);
        assert_eq!(
            highest_image("› [Image #1] wrapped\n  [Image #2]\nGPT-6.1-Sol"),
            2
        );
    }
    #[test]
    fn codex_recognizes_the_current_model_status_below_the_composer() {
        let footer = "  gpt-5.4 default · /private/tmp/work\n  ← for agents · ? for shortcuts";
        let screen = format!("› [Image #1] Explain GPT-5\n\n{footer}");
        assert!(ready(Agent::Codex, &screen));
        assert_eq!(highest_image(&screen), 1);
        assert!(!ready(Agent::Codex, &format!("{footer}\n› Ask Codex to do anything")));
        assert!(!ready(Agent::Codex, "› Ask Codex to do anything\n  ← for agents · ? for shortcuts"));
        assert!(!ready(Agent::Codex, "› Ask Codex to do anything\n  gpt-test · starting"));
        assert_eq!(highest_image("› New draft\n  gpt-5.4 default · /tmp/[Image #12]"), 0);
    }

    #[test]
    fn process_scan_has_a_global_budget() {
        assert!(agent_in_group(std::process::id(), 1, 0, &mut 0).is_none());
    }
    #[test]
    fn claude_code_composer_and_footer_are_recognized() {
        let screen = "❯ [Image #1] old turn\n⏺ [Image #7] reply\n❯ [Image #2]\n────\n  ⏵⏵ auto mode on (shift+tab to cycle)";
        assert_eq!(highest_image(screen), 2);
        assert!(ready(Agent::Claude, "  ? for shortcuts"));
        assert!(!ready(Agent::Claude, "Welcome to Claude Code"));
        // Shortened footers keep only the permission-mode line.
        for footer in [
            "  ⏵⏵ auto mode on · 1 shell",
            "  ⏵⏵ accept edits on",
            "  ⏸ plan mode on · ← 1 agent",
        ] {
            assert!(ready(Agent::Claude, footer), "{footer}");
            let screen = format!("❯ [Image #1] old\n⏺ done\n❯ [Image #3]\n────\n{footer}");
            assert_eq!(highest_image(&screen), 3, "{footer}");
        }
        // Model output that merely mentions a mode is not a footer.
        assert!(!ready(Agent::Claude, "⏺ I turned auto mode on for you"));
        assert!(!ready(Agent::Claude, "  ⏵⏵ starting"));
        assert!(!ready(Agent::Codex, "  ? for shortcuts"));
    }
    #[test]
    fn foreground_agents_are_identified_by_their_executable() {
        use std::os::unix::process::CommandExt;
        let dir = std::env::temp_dir().join(format!(
            "ruwac-agent-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let cases = [
            ("codex", Some(Agent::Codex)),
            ("claude", Some(Agent::Claude)),
            ("kimi", Some(Agent::Kimi)),
            ("kimi-code", Some(Agent::Kimi)),
            ("claude/versions/9.9.9", Some(Agent::Claude)),
            // npm installs ship the native binary as bin/claude.exe on Linux.
            (
                "@anthropic-ai/claude-code/bin/claude.exe",
                Some(Agent::Claude),
            ),
            (
                "@anthropic-ai/claude-code-linux-x64/claude.exe",
                Some(Agent::Claude),
            ),
            ("other/bin/claude.exe", None),
            ("other/versions/9.9.9", None),
            ("sleep", None),
        ];
        for (index, (relative, expected)) in cases.into_iter().enumerate() {
            let exe = dir.join(index.to_string()).join(relative);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::copy(test_sleep(), &exe).unwrap();
            let mut child =
                spawn_test_command(std::process::Command::new(&exe).arg("5").process_group(0))
                    .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            let pid = child.id();
            let found = foreground_provider_process(pid);
            if found.is_some_and(|(agent, _)| agent == Agent::Kimi) {
                assert!(foreground_agent(pid).is_none());
            }
            child.kill().unwrap();
            child.wait().unwrap();
            assert_eq!(found, expected.map(|agent| (agent, pid)), "{relative}");
        }
        fs::remove_dir_all(dir).unwrap();
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn node_kimi_requires_the_official_package_entrypoint() {
        let proc_dir = "/proc/self";
        assert!(kimi_node_entry(
            proc_dir,
            Path::new("/usr/lib/node_modules/@moonshot-ai/kimi-code/dist/main.mjs")
        ));
        assert!(!kimi_node_entry(
            proc_dir,
            Path::new("/usr/lib/node_modules/other/kimi-code/dist/main.mjs")
        ));
        assert!(!kimi_node_entry(
            proc_dir,
            Path::new("/usr/lib/node_modules/@moonshot-ai/kimi-code/dist/main.mjs.bak")
        ));
    }

    #[test]
    fn rewritten_kimi_node_title_requires_matching_task_name_and_blank_arguments() {
        assert!(!kimi_node_title(b"kimi-code\0\0", || Ok("node\n".into())));
        assert!(kimi_node_title(b"kimi-code\0\0\0", || Ok(
            "kimi-code\n".into()
        )));
        assert!(!kimi_node_title(
            b"kimi-code\0worker.mjs\0",
            || unreachable!()
        ));
        assert!(!kimi_node_title(b"other-kimi-code\0\0", || unreachable!()));
        assert!(!kimi_node_title(b"kimi-code\0\0", || Err(
            io::Error::other("Gone")
        )));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copied_executable_busy_writer_is_retried_then_reaped() {
        let dir = std::env::temp_dir().join(format!(
            "ruwac-exec-retry-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir(&dir).unwrap();
        let executable = dir.join("true");
        fs::copy("/usr/bin/true", &executable).unwrap();
        let writer = fs::OpenOptions::new()
            .write(true)
            .open(&executable)
            .unwrap();
        assert_eq!(
            std::process::Command::new(&executable)
                .spawn()
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ETXTBSY)
        );
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(writer);
        });
        let spawned = spawn_test_command(&mut std::process::Command::new(&executable));
        release.join().unwrap();
        let mut child = spawned.unwrap();
        assert!(child.wait().unwrap().success());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn executable_retry_preserves_other_errors_and_deadline() {
        use std::time::{Duration, Instant};
        let mut attempts = 0;
        let error = retry_test_spawn::<()>(
            || {
                attempts += 1;
                Err(io::Error::from_raw_os_error(libc::EACCES))
            },
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));
        assert_eq!(attempts, 1);
        attempts = 0;
        let error = retry_test_spawn::<()>(
            || {
                attempts += 1;
                Err(io::Error::from_raw_os_error(libc::ETXTBSY))
            },
            Instant::now() + Duration::from_millis(30),
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ETXTBSY));
        // A preempted test may first observe the error after its deadline.
        assert!((1..=10).contains(&attempts));
        attempts = 0;
        let value = retry_test_spawn(
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(io::Error::from_raw_os_error(libc::ETXTBSY))
                } else {
                    Ok(42)
                }
            },
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(attempts, 3);
    }
}
