//! Small on-disk caches that make launches and channel switches feel instant:
//! the latest page of each recently opened channel is kept, shown at once
//! when the channel opens again, then replaced by the fresh page from Discord;
//! and a snapshot of the account from the last READY (servers, channels, DMs,
//! friends, read states), shown while the gateway is still connecting.
//! (Images have their own cache in `net_images`.)
//!
//! MessageLogger's kept messages (deleted messages and edit histories) are
//! kept there too (`logger-v1/`), sealed the same way, so they are still
//! there after RustCord restarts.
//!
//! Both are kept per account (`accounts/<user ID>/` in the cache folder).
//! Messages and the account's servers and friends are private: on Windows
//! they are sealed before they touch the disk (see [`seal`]), as a file in the
//! cache folder is otherwise readable by whoever gets hold of the disk. On
//! Linux and macOS they are stored as is, in a folder only this user can open
//! (see [`make_folders_private`]).

use discord::model::{DeletedStyle, Id, Message, PastEdit};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};
use std::path::PathBuf;

/// How many channels' latest pages to keep.
const MAX_CHANNELS: usize = 200;
/// Messages kept per channel: at least one page, and all of today's
/// (up to `MAX_PER_CHANNEL`).
const PER_CHANNEL: usize = 50;
const MAX_PER_CHANNEL: usize = 1000;
/// The READY snapshot (zlib-compressed JSON, sealed). Bump when its shape changes.
const READY_FILE: &str = "ready-v2.bin";
const SOCIAL_FILE: &str = "social-v1.bin";
/// What the RustCord registry said about the profiles opened (sealed JSON).
const REGISTRY_FILE: &str = "registry-v1.bin";
/// Where channels' pages go (sealed JSON).
const MESSAGES_DIR: &str = "msgs-v2";
/// Where MessageLogger's kept messages go (sealed JSON), per channel.
const LOGGED_DIR: &str = "logger-v1";
/// What earlier versions left at the top of the cache folder, removed at
/// start: files written unsealed, and the single account's snapshot and
/// messages from before accounts had folders of their own (taken over at
/// the first start, see `accounts::Saved::load`; an older RustCord run since
/// may have written them again).
const STALE: [&str; 4] = ["msgs-v1", "ready-v1.json.z", READY_FILE, MESSAGES_DIR];

/// Sealing with Windows' data protection (DPAPI): what is written can only be
/// read back by this Windows account on this PC. A copied disk, a backup or
/// another account sees nothing. (A program running as you can still ask
/// Windows to open it, exactly as with the saved login.)
mod seal {
    /// Starts every sealed file (and names the format).
    const MAGIC: &[u8; 4] = b"RCS1";

    pub fn seal(plain: &[u8]) -> Option<Vec<u8>> {
        let body = protect(plain, true)?;
        let mut out = Vec::with_capacity(MAGIC.len() + body.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&body);
        Some(out)
    }

    /// None for anything that isn't a file sealed by this account.
    pub fn open(sealed: &[u8]) -> Option<Vec<u8>> {
        protect(sealed.strip_prefix(MAGIC)?, false)
    }

    #[cfg(windows)]
    fn protect(data: &[u8], seal: bool) -> Option<Vec<u8>> {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};
        let input = CRYPT_INTEGER_BLOB { cbData: u32::try_from(data.len()).ok()?, pbData: data.as_ptr() as *mut u8 };
        let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: `input` describes `data` (only read); Windows allocates
        // `output`, which is copied out and freed with LocalFree as documented.
        unsafe {
            let ok = if seal {
                CryptProtectData(&input, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
            } else {
                CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
            };
            if ok == 0 || output.pbData.is_null() {
                return None;
            }
            let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(output.pbData.cast());
            Some(out)
        }
    }

    /// (Other systems have no equivalent wired up yet: stored as is, in a
    /// folder only this user can open, see `make_folders_private`.)
    #[cfg(not(windows))]
    fn protect(data: &[u8], _seal: bool) -> Option<Vec<u8>> {
        Some(data.to_vec())
    }
}

/// Create RustCord's two folders, this cache folder and the config folder
/// (saved accounts, settings, the log), and let only this user open them,
/// before anything is written there. Everything RustCord keeps is below them,
/// so nothing inside needs its own mode, and folders made by an earlier
/// version are tightened at the next start. Without this they get whatever
/// the umask gives, usually readable by every account on the machine. (On
/// Windows the profile folder is already the user's own, and the caches are
/// sealed, see [`seal`].)
pub fn make_folders_private() {
    #[cfg(unix)]
    {
        for root in [crate::paths::cache_dir(), crate::paths::config_dir()].into_iter().flatten() {
            make_private(&root);
        }
    }
}

/// Create `dir` if needed and set it to 0700 (best effort: RustCord still
/// starts if it can't).
#[cfg(unix)]
fn make_private(dir: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
}

/// Remove what earlier versions left behind (at start-up, after the saved
/// accounts were read).
pub fn remove_stale() {
    // API responses saved by the RUSTCORD_DUMP_API developer hook (account
    // data, in plain JSON): gone unless that hook is in use right now.
    if crate::diagnostics::dev_var_os("RUSTCORD_DUMP_API").is_none() {
        if let Some(d) = crate::paths::config_dir() {
            remove_tree(&d.join("api-dump"));
        }
    }
    let Some(root) = crate::paths::cache_dir() else { return };
    for name in STALE {
        remove_tree(&root.join(name));
    }
}

/// Delete a file or a whole folder; true once nothing is left of it.
/// `remove_dir_all` refuses a folder reached through a redirected path (it
/// answers "reparse point encountered" where the profile folder is mapped from
/// elsewhere), so what it leaves is deleted piece by piece: private data is
/// never kept just because the quick way was refused.
pub fn remove_tree(path: &std::path::Path) -> bool {
    if path.is_dir() && std::fs::remove_dir_all(path).is_err() {
        if let Ok(rd) = std::fs::read_dir(path) {
            for e in rd.flatten() {
                remove_tree(&e.path());
            }
        }
        let _ = std::fs::remove_dir(path);
    } else if path.is_file() {
        let _ = std::fs::remove_file(path);
    }
    !path.exists()
}

fn account_root(account: Id) -> Option<PathBuf> {
    Some(crate::paths::cache_dir()?.join("accounts").join(account.to_string()))
}

fn dir(account: Id) -> Option<PathBuf> {
    let d = account_root(account)?.join(MESSAGES_DIR);
    std::fs::create_dir_all(&d).ok()?;
    Some(d)
}

/// Move a single-login version's snapshot and messages under its account.
pub fn adopt_legacy(account: Id) {
    let (Some(root), Some(new)) = (crate::paths::cache_dir(), account_root(account)) else { return };
    if std::fs::create_dir_all(&new).is_err() {
        return;
    }
    for name in [READY_FILE, MESSAGES_DIR] {
        if root.join(name).exists() {
            let _ = std::fs::rename(root.join(name), new.join(name));
        }
    }
}

/// The channel's last cached page (oldest → newest), if any.
pub fn load_messages(account: Id, channel: Id) -> Option<Vec<Message>> {
    let bytes = seal::open(&std::fs::read(dir(account)?.join(format!("{channel}.bin"))).ok()?)?;
    let mut list: Vec<Message> = serde_json::from_slice(&bytes).ok()?;
    list.sort_by_key(|m| m.id);
    (!list.is_empty()).then_some(list)
}

/// Write then rename, so a half-written file is never read. The temporary
/// name is the writer's alone: two windows (or two background saves) may
/// write the same file at once.
fn write_atomically(path: &std::path::Path, bytes: &[u8]) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_extension(format!("{}.{}.part", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    if std::fs::write(&tmp, bytes).is_ok() {
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}


/// Remember a channel's newest messages (in the background): a page, or
/// everything from today if there's more. (Deleted messages kept by
/// MessageLogger are not Discord's history; `save_logged_change` keeps them.)
pub fn save_messages(account: Id, channel: Id, list: &[Message]) {
    let today = crate::store::today_start_id();
    let keep: Vec<Message> = list
        .iter()
        .rev()
        .filter(|m| !m.meta.pending && !m.meta.failed && !m.meta.deleted)
        .enumerate()
        .take_while(|(i, m)| *i < PER_CHANNEL || m.id >= today)
        .map(|(_, m)| m.clone())
        .take(MAX_PER_CHANNEL)
        .collect();
    if keep.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new().name("rustcord-cache".into()).spawn(move || {
        let Some(d) = dir(account) else { return };
        let Some(sealed) = serde_json::to_vec(&keep).ok().and_then(|json| seal::seal(&json)) else { return };
        write_atomically(&d.join(format!("{channel}.bin")), &sealed);
        prune(&d);
    });
}

// ---- MessageLogger's kept messages -----------------------------------------

/// A message MessageLogger keeps (a deleted message, or one with an edit
/// history), with the client-side state `Message` itself doesn't serialize.
#[derive(Serialize, Deserialize)]
struct LoggedEntry {
    message: Message,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    deleted_style: DeletedStyle,
    #[serde(default)]
    edit_history: Vec<PastEdit>,
    #[serde(default)]
    edits_inline: bool,
}

impl LoggedEntry {
    fn of(m: &Message) -> Option<Self> {
        (m.meta.deleted || !m.meta.edit_history.is_empty()).then(|| Self {
            message: m.clone(),
            deleted: m.meta.deleted,
            deleted_style: m.meta.deleted_style,
            edit_history: m.meta.edit_history.clone(),
            edits_inline: m.meta.edits_inline,
        })
    }

    fn into_message(self) -> Message {
        let mut message = self.message;
        message.meta.deleted = self.deleted;
        message.meta.deleted_style = self.deleted_style;
        message.meta.edit_history = self.edit_history;
        message.meta.edits_inline = self.edits_inline;
        message
    }
}

fn logged_entries(list: &[Message]) -> Vec<LoggedEntry> {
    list.iter()
        .filter(|m| !m.meta.pending && !m.meta.failed && !m.meta.fake)
        .filter_map(LoggedEntry::of)
        .collect()
}

fn encode_logged(entries: &[LoggedEntry]) -> Option<Vec<u8>> {
    serde_json::to_vec(entries).ok().and_then(|json| seal::seal(&json))
}

fn decode_logged(bytes: &[u8]) -> Option<Vec<Message>> {
    let json = seal::open(bytes)?;
    let entries: Vec<LoggedEntry> = serde_json::from_slice(&json).ok()?;
    let mut out: Vec<Message> = entries.into_iter().map(LoggedEntry::into_message).collect();
    out.sort_by_key(|m| m.id);
    out.dedup_by_key(|m| m.id);
    Some(out)
}

fn logged_path(account: Id, channel: Id) -> Option<PathBuf> {
    Some(account_root(account)?.join(LOGGED_DIR).join(format!("{channel}.bin")))
}

/// The messages MessageLogger keeps in a channel (deleted messages and edit
/// histories), oldest first.
pub fn load_logged_messages(account: Id, channel: Id) -> Vec<Message> {
    logged_path(account, channel)
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|bytes| decode_logged(&bytes))
        .unwrap_or_default()
}

fn write_logged(path: &std::path::Path, list: &[Message]) {
    let entries = logged_entries(list);
    if entries.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    let Some(sealed) = encode_logged(&entries) else { return };
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    write_atomically(path, &sealed);
}

/// Put one message's change into an already loaded channel log: replace or
/// remove `id`, add `message` if it has a deleted mark or edit history.
/// True when the log changed.
fn apply_logged_change(list: &mut Vec<Message>, id: Id, message: Option<&Message>) -> bool {
    let before = list.len();
    list.retain(|m| m.id != id);
    let mut changed = list.len() != before;
    if let Some(m) = message {
        if m.meta.deleted || !m.meta.edit_history.is_empty() {
            list.push(m.clone());
            changed = true;
        }
    }
    changed
}

/// Add, update or remove one message in a channel's kept log on disk (see
/// [`load_logged_messages`]). The rest of the channel's kept messages stay,
/// whichever part of the channel the window is showing.
pub fn save_logged_change(account: Id, channel: Id, id: Id, message: Option<&Message>) {
    let Some(path) = logged_path(account, channel) else { return };
    let mut list = load_logged_messages(account, channel);
    if apply_logged_change(&mut list, id, message) {
        list.sort_unstable_by_key(|m| m.id);
        list.dedup_by_key(|m| m.id);
        write_logged(&path, &list);
    }
}

/// Keep only the most recently written channels.
fn prune(d: &std::path::Path) {
    let Ok(rd) = std::fs::read_dir(d) else { return };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> =
        rd.flatten().filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path()))).collect();
    if files.len() <= MAX_CHANNELS {
        return;
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    for (_, p) in files.into_iter().skip(MAX_CHANNELS) {
        let _ = std::fs::remove_file(p);
    }
}

// ---- READY snapshot ---------------------------------------------------------

fn ready_path(account: Id) -> Option<PathBuf> {
    let root = account_root(account)?;
    std::fs::create_dir_all(&root).ok()?;
    Some(root.join(READY_FILE))
}

/// Keep the account snapshot from a READY payload (in the background).
/// Presences, voice states and the session are left out: they're stale by
/// the next launch, and the live gateway brings them anyway.
pub fn save_ready(account: Id, mut d: Value) {
    if let Value::Object(m) = &mut d {
        for k in ["merged_presences", "presences", "sessions", "session_id", "resume_gateway_url"] {
            m.remove(k);
        }
        if let Some(Value::Object(u)) = m.get_mut("user") {
            // Nothing the UI shows; keep private details off the disk.
            for k in ["email", "phone", "mfa_enabled", "nsfw_allowed", "verified"] {
                u.remove(k);
            }
        }
        if let Some(Value::Array(guilds)) = m.get_mut("guilds") {
            for g in guilds.iter_mut() {
                if let Value::Object(g) = g {
                    g.remove("presences");
                    g.remove("voice_states");
                    // A saved event may have ended since: the next READY has them.
                    g.remove("guild_scheduled_events");
                }
            }
        }
    }
    let _ = std::thread::Builder::new().name("rustcord-cache".into()).spawn(move || {
        let Some(path) = ready_path(account) else { return };
        // Written straight into the compressor: the account as JSON text
        // (~8 MB on a big account) is never held in memory whole.
        let mut enc = flate2::write::ZlibEncoder::new(Vec::with_capacity(2 * 1024 * 1024), flate2::Compression::fast());
        let mut out = std::io::BufWriter::with_capacity(64 * 1024, &mut enc);
        if serde_json::to_writer(&mut out, &d).is_err() || out.flush().is_err() {
            return;
        }
        drop((out, d));
        // (Built by the network thread, which only now can let it go.)
        crate::diagnostics::release_everywhere();
        if let Some(bytes) = enc.finish().ok().and_then(|z| seal::seal(&z)) {
            write_atomically(&path, &bytes);
            log::info!("cache: account snapshot saved ({} KB)", bytes.len() / 1024);
        }
    });
}

/// The account as of the last READY, read from disk (see [`show_ready`]).
/// Dropped, it goes back to the thread that read it, to be freed there.
pub struct Snapshot {
    value: Option<Value>,
    home: std::sync::mpsc::Sender<Value>,
}

impl std::ops::Deref for Snapshot {
    type Target = Value;
    fn deref(&self) -> &Value {
        self.value.as_ref().expect("a snapshot holds its value until dropped")
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if let Some(v) = self.value.take() {
            let _ = self.home.send(v);
        }
    }
}

/// Read `account`'s snapshot, if it has one, on a thread of its own and hand
/// it to `show`. That thread waits for the snapshot to be done with and frees
/// it itself: memory a thread frees goes straight back to the allocator,
/// while memory freed by another thread waits for its owner to allocate
/// again (for a pool thread, maybe not for a long while), keeping start-up's
/// one-off ~25 MB of account JSON in RAM.
pub fn show_ready(account: Id, show: impl FnOnce(Snapshot) + Send + 'static) {
    let _ = std::thread::Builder::new().name("rustcord-snapshot".into()).spawn(move || {
        let start = std::time::Instant::now();
        let Some(value) = load_ready(account) else { return };
        log::info!("cache: account snapshot read in {} ms", start.elapsed().as_millis());
        let (home, back) = std::sync::mpsc::channel();
        show(Snapshot { value: Some(value), home });
        drop(back.recv());
        crate::diagnostics::release_this_threads_memory();
    });
}

/// The account as of the last READY, if a snapshot exists.
fn load_ready(account: Id) -> Option<Value> {
    let bytes = seal::open(&std::fs::read(ready_path(account)?).ok()?)?;
    // (Room for the text at once: it is ~6 times the compressed size, and a
    // guess too small doubles the buffer, copying it. Room left over is never
    // touched, so it takes no RAM.)
    let mut json = String::with_capacity(bytes.len() * 8);
    flate2::read::ZlibDecoder::new(&bytes[..]).read_to_string(&mut json).ok()?;
    let v = discord::gateway::parse_ready(&json).ok()?;
    (v["user"]["id"].as_str() == Some(account.to_string().as_str())).then_some(v)
}

/// RelationshipNotifier's copy of an account's friends, groups and servers
/// (see `social_watch`), as it was saved.
pub fn load_social(account: Id) -> Option<Vec<u8>> {
    load_sealed(account, SOCIAL_FILE)
}

/// Keep that copy (a few KB, and rarely: written right away, so two quick
/// changes can't overtake each other).
pub fn save_social(account: Id, json: &[u8]) {
    save_sealed(account, SOCIAL_FILE, json);
}

pub fn forget_social(account: Id) {
    forget_file(account, SOCIAL_FILE);
}

/// The RustCord registry's answers about the profiles this account opened
/// (`registry::encode_known`), as saved.
pub fn load_registry(account: Id) -> Option<Vec<u8>> {
    load_sealed(account, REGISTRY_FILE)
}

/// Keep those answers (up to ~100 KB, at most once a minute).
pub fn save_registry(account: Id, json: &[u8]) {
    save_sealed(account, REGISTRY_FILE, json);
}

pub fn forget_registry(account: Id) {
    forget_file(account, REGISTRY_FILE);
}

fn load_sealed(account: Id, name: &str) -> Option<Vec<u8>> {
    seal::open(&std::fs::read(account_root(account)?.join(name)).ok()?)
}

fn save_sealed(account: Id, name: &str, plain: &[u8]) {
    let Some(root) = account_root(account) else { return };
    let Some(sealed) = seal::seal(plain) else { return };
    if std::fs::create_dir_all(&root).is_ok() {
        write_atomically(&root.join(name), &sealed);
    }
}

fn forget_file(account: Id, name: &str) {
    if let Some(root) = account_root(account) {
        let _ = std::fs::remove_file(root.join(name));
    }
}

/// Forget what is kept for one account (it logged out, or its login was rejected).
pub fn forget_account(account: Id) {
    if let Some(root) = account_root(account) {
        remove_tree(&root);
    }
}

/// Forget what the accounts share (the last one logged out): the pictures
/// and clips kept on disk (avatars, attachments from DMs) and the provider
/// players' sign-ins.
pub fn clear_shared() {
    // (Thousands of small files: off the UI thread.)
    let _ = std::thread::Builder::new().name("rustcord-cache".into()).spawn(|| {
        crate::net_images::clear_disk();
        crate::video_player::clear_temp();
        // The provider players' profile: their cookies, so a Spotify or YouTube
        // sign-in. Its browser lets go of the files a moment after the player
        // closes, hence the retries.
        if let Some(players) = crate::paths::cache_dir().map(|r| r.join("embed-player")) {
            for _ in 0..12 {
                if remove_tree(&players) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::seal;
    use discord::model::{DeletedStyle, Id, Message, PastEdit};

    #[test]
    fn logged_messages_round_trip_with_their_state() {
        let ch = Id(2);
        let mut deleted = Message { id: Id(1), channel_id: ch, content: "gone".into(), ..Default::default() };
        deleted.meta.deleted = true;
        deleted.meta.deleted_style = DeletedStyle::Overlay;
        let mut edited = Message { id: Id(2), channel_id: ch, content: "new".into(), ..Default::default() };
        edited.meta.edit_history.push(PastEdit { content: "old".into(), timestamp: Some("t".into()) });
        edited.meta.edits_inline = true;
        let plain = Message { id: Id(3), channel_id: ch, content: "normal".into(), ..Default::default() };
        let entries = super::logged_entries(&[deleted, edited, plain]);
        assert_eq!(entries.len(), 2);
        let sealed = super::encode_logged(&entries).expect("sealing");
        #[cfg(windows)]
        assert!(!sealed.windows(4).any(|w| w == b"gone"));
        let back = super::decode_logged(&sealed).expect("reading back");
        assert_eq!(back.iter().map(|m| m.id.0).collect::<Vec<_>>(), [1, 2]);
        assert!(back[0].meta.deleted && back[0].meta.deleted_style == DeletedStyle::Overlay);
        assert_eq!(back[1].meta.edit_history[0].content, "old");
        assert!(back[1].meta.edits_inline);
        assert!(super::decode_logged(b"[]").is_none());
    }

    #[test]
    fn one_logged_change_keeps_the_rest_of_the_channel() {
        let ch = Id(2);
        let mut gone = Message { id: Id(1), channel_id: ch, content: "gone".into(), ..Default::default() };
        gone.meta.deleted = true;
        let mut hist = Message { id: Id(2), channel_id: ch, content: "now".into(), ..Default::default() };
        hist.meta.edit_history.push(PastEdit { content: "before".into(), timestamp: None });
        let mut list = vec![gone, hist];
        // Another message's change doesn't touch them.
        let mut third = Message { id: Id(3), channel_id: ch, content: "third".into(), ..Default::default() };
        third.meta.deleted = true;
        assert!(super::apply_logged_change(&mut list, Id(3), Some(&third)));
        assert_eq!(list.iter().map(|m| m.id.0).collect::<Vec<_>>(), [1, 2, 3]);
        // Clearing one message's history removes only that message.
        let cleared = Message { id: Id(2), channel_id: ch, content: "now".into(), ..Default::default() };
        assert!(super::apply_logged_change(&mut list, Id(2), Some(&cleared)));
        assert_eq!(list.iter().map(|m| m.id.0).collect::<Vec<_>>(), [1, 3]);
        // Removing a kept message, and a message with nothing kept.
        assert!(super::apply_logged_change(&mut list, Id(1), None));
        assert!(!super::apply_logged_change(&mut list, Id(1), None));
        assert!(super::apply_logged_change(&mut list, Id(3), Some(&cleared)));
        assert!(list.is_empty());
    }

    #[test]
    fn folders_are_removed_whole() {
        let root = std::env::temp_dir().join(format!("rustcord-cache-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("a").join("b")).unwrap();
        std::fs::write(root.join("a").join("b").join("1.bin"), b"x").unwrap();
        std::fs::write(root.join("2.bin"), b"x").unwrap();
        assert!(super::remove_tree(&root) && !root.exists());
        // Nothing there is nothing left.
        assert!(super::remove_tree(&root));
    }

    #[cfg(unix)]
    #[test]
    fn folders_are_private_to_this_user() {
        use std::os::unix::fs::PermissionsExt;
        fn mode(p: &std::path::Path) -> u32 {
            std::fs::metadata(p).unwrap().permissions().mode() & 0o777
        }
        let root = std::env::temp_dir().join(format!("rustcord-private-test-{}", std::process::id()));
        let dir = root.join("rustcord");
        super::make_private(&dir);
        assert_eq!(mode(&dir), 0o700);
        // A folder an earlier version left open is closed too.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        super::make_private(&dir);
        assert_eq!(mode(&dir), 0o700);
        assert!(super::remove_tree(&root));
    }

    #[test]
    fn sealed_data_opens_again_and_is_not_readable_on_disk() {
        let plain = br#"[{"id":"1","content":"a private message"}]"#;
        let sealed = seal::seal(plain).expect("sealing");
        assert_eq!(seal::open(&sealed).as_deref(), Some(&plain[..]));
        // Unsealed files (an older version's) are not read.
        assert_eq!(seal::open(plain), None);
        #[cfg(windows)]
        {
            assert!(!sealed.windows(7).any(|w| w == b"private"));
            // Nor are damaged ones.
            let mut damaged = sealed.clone();
            let last = damaged.len() - 1;
            damaged[last] ^= 0xff;
            assert_eq!(seal::open(&damaged), None);
            assert_eq!(seal::open(b"RCS1"), None);
        }
    }
}
