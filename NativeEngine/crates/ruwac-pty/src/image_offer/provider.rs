//! One-shot PNG offer for the native clipboard subprocess of a managed agent.
use super::{
    LEASE, MAX_MESSAGE, Offer, Process, claim_for_provider, private, provider_directory,
    receive_until, send,
};
use std::{
    fs,
    io::{self, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, symlink},
        net::UnixStream,
    },
    path::PathBuf,
    time::{Duration, Instant},
};

pub const MAX_PNG: usize = 64 * 1024 * 1024;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const LIST_TYPES: &[u8] = b"list";
const READ_PNG: &[u8] = b"png";
const MIME: &[u8] = b"image/png\n";
pub const ENABLED_ENV: &str = "RUWAC_KIMI_CLIPBOARD";

/// Install the existing executable as a clipboard helper in a private PATH
/// directory. Managed headless agent launches opt in after loading their shell
/// configuration. An existing alias for a different installation is preserved.
pub fn helper_directory() -> io::Result<PathBuf> {
    let root = provider_directory(true)?.join("provider-bin");
    match fs::DirBuilder::new().mode(0o700).create(&root) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    private(&root, 0o700, false)?;
    let executable = std::env::current_exe()?;
    let helper = root.join("wl-paste");
    match symlink(&executable, &helper) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let metadata = fs::symlink_metadata(&helper)?;
    if !metadata.file_type().is_symlink()
        || metadata.uid() != unsafe { libc::geteuid() }
        || fs::read_link(helper)? != executable
    {
        return Err(io::Error::other(
            "Private provider clipboard helper does not match this installation",
        ));
    }
    Ok(root)
}

/// The actual provider must have opted in during its managed launch.
pub fn enabled(process: Process) -> bool {
    use std::io::Read;

    let mut bytes = Vec::new();
    process.live()
        && fs::File::open(format!("/proc/{}/environ", process.pid))
            .and_then(|file| file.take(128 * 1024).read_to_end(&mut bytes))
            .is_ok()
        && bytes
            .split(|byte| *byte == 0)
            .any(|entry| entry == b"RUWAC_KIMI_CLIPBOARD=1")
        && process.live()
}

/// Reply to MIME probes and consume the image on the first PNG read.
/// Call from a bounded worker after validating the PNG and target.
pub fn serve(offer: Offer, png: &[u8], allowed: impl Fn() -> bool) -> io::Result<bool> {
    if png.len() > MAX_PNG || !png.starts_with(PNG_SIGNATURE) {
        return Err(io::Error::other("Invalid provider clipboard PNG"));
    }
    let live = || allowed() && offer.expected.live() && Instant::now() < offer.until;
    while let Some(mut peer) = offer.accept_provider_child(live)? {
        let request = receive_until(&mut peer, live, MAX_MESSAGE, offer.until)?;
        match request.as_slice() {
            LIST_TYPES => send(&mut peer, MIME)?,
            READ_PNG => {
                peer.set_write_timeout(Some(Duration::from_millis(16)))?;
                let header = (png.len() as u32).to_be_bytes();
                write_while_live(&mut peer, &header, live)?;
                write_while_live(&mut peer, png, live)?;
                return Ok(true);
            }
            _ => return Err(io::Error::other("Unknown provider clipboard request")),
        }
    }
    Ok(false)
}

fn write_while_live(
    stream: &mut UnixStream,
    mut data: &[u8],
    live: impl Fn() -> bool,
) -> io::Result<()> {
    while !data.is_empty() {
        if !live() {
            return Err(io::Error::other("Provider clipboard offer revoked"));
        }
        match stream.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Accept only the native wl-paste invocations used for PNG attachment.
/// Other invocations are left to the normal clipboard utility.
pub fn read(args: &[String]) -> io::Result<Option<Vec<u8>>> {
    let (request, limit) = match args {
        [list] if list == "--list-types" => (LIST_TYPES, MIME.len()),
        [kind, mime, newline]
            if kind == "--type" && mime == "image/png" && newline == "--no-newline" =>
        {
            (READ_PNG, MAX_PNG)
        }
        _ => return Ok(None),
    };
    let Some((mut stream, _cancel)) = claim_for_provider()? else {
        return Ok(None);
    };
    send(&mut stream, request)?;
    let data = receive_until(&mut stream, || true, limit, Instant::now() + LEASE)?;
    match request {
        LIST_TYPES if data == MIME => Ok(Some(data)),
        READ_PNG if data.starts_with(PNG_SIGNATURE) => Ok(Some(data)),
        _ => Err(io::Error::other("Invalid provider clipboard reply")),
    }
}
