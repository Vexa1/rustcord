//! Saved accounts, for switching between them as Discord's "Switch Accounts" does.
//!
//! Each account's token is kept in the OS credential store (Windows Credential
//! Manager) under its user ID; on macOS in a file only you can read, encrypted for
//! this Mac (see [`login_file`]). `accounts.json` in the config folder holds only
//! what the switcher shows (ID, names, avatar) and which account is active.
//! Each account has its own folder for what belongs to it alone: its place in
//! the app and last status (config), and its account snapshot and cached
//! messages (cache, see `cache.rs`).

use base64::Engine;
use discord::model::{Id, User};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Discord's own limit on accounts to switch between.
pub const MAX: usize = 5;

const SERVICE: &str = "RustCord";
/// The one credential versions before account switching kept.
const LEGACY_ENTRY: &str = "discord-token";
const FILE: &str = "accounts.json";

/// What the switcher shows of a saved account.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Account {
    pub id: Id,
    pub username: String,
    pub global_name: Option<String>,
    pub avatar: Option<String>,
}

impl Account {
    /// As a `User`, for the shared avatar and name helpers.
    pub fn user(&self) -> User {
        User { id: self.id, username: self.username.clone(), global_name: self.global_name.clone(), avatar: self.avatar.clone(), ..Default::default() }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    /// In the order they were added (the switcher's order).
    pub list: Vec<Account>,
    pub active: Option<Id>,
}

/// The account's own config folder (its place in the app, its last status).
pub fn config_folder(id: Id) -> Option<PathBuf> {
    crate::paths::config_dir().map(|d| d.join("accounts").join(id.to_string()))
}

/// `rustcord.exe --logout-all` (the uninstaller, when deleting the saved
/// login): log every saved account out at Discord, so its token stops
/// working, then forget it here. Gives each 10 seconds; offline, the logins
/// are still deleted from this PC.
pub fn log_out_all() {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
    let mut saved = Saved::load();
    for (id, token) in saved.all_logins() {
        let http = discord::Http::new(Some(token));
        let _ = rt.block_on(async { tokio::time::timeout(std::time::Duration::from_secs(10), http.logout()).await });
        match id {
            Some(id) => saved.forget(id),
            None => {
                if let Some(e) = entry(LEGACY_ENTRY) {
                    let _ = e.delete_credential();
                }
            }
        }
    }
}

fn entry(name: &str) -> Option<keyring::Entry> {
    keyring::Entry::new(SERVICE, name).ok()
}

fn entry_name(id: Id) -> String {
    format!("{LEGACY_ENTRY}:{id}")
}

/// macOS's Keychain ties an item to the exact program that saved it unless Apple knows its
/// developer, so every new version of RustCord was a stranger to it: it asked for the
/// Keychain's password, or looked logged out. The login is a file instead, beside the
/// account's settings: readable by your user alone, and encrypted with a key made from this
/// Mac's hardware id, so a copy of it in a backup or on another computer says nothing.
/// (A program running as you could still work that key out, as it could read a browser's
/// cookies.)
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(test, allow(dead_code))]
mod login_file {
    use chacha20poly1305::{aead::{Aead, KeyInit, Payload}, ChaCha20Poly1305, Nonce};
    use discord::model::Id;
    use std::path::{Path, PathBuf};

    const NONCE: usize = 12;

    pub fn path(id: Id) -> Option<PathBuf> {
        super::config_folder(id).map(|d| d.join("login"))
    }

    /// What this Mac is known by, whatever is installed on it.
    #[cfg(target_os = "macos")]
    pub fn machine() -> Option<[u8; 16]> {
        extern "C" {
            fn gethostuuid(id: *mut u8, wait: *const libc::timespec) -> i32;
        }
        let mut id = [0u8; 16];
        let wait = libc::timespec { tv_sec: 1, tv_nsec: 0 };
        // SAFETY: fills the 16 bytes of a uuid_t, waiting for at most `wait`.
        (unsafe { gethostuuid(id.as_mut_ptr(), &wait) } == 0).then_some(id)
    }

    fn cipher(machine: &[u8; 16]) -> ChaCha20Poly1305 {
        use sha2::{Digest, Sha256};
        let key = Sha256::new().chain_update(b"RustCord saved login 1").chain_update(machine).finalize();
        ChaCha20Poly1305::new(&key)
    }

    pub fn write(file: &Path, machine: &[u8; 16], id: Id, token: &str) -> std::io::Result<()> {
        use std::io::Write;
        let nonce: [u8; NONCE] = rand::random();
        let sealed = cipher(machine)
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: token.as_bytes(), aad: &id.0.to_le_bytes() })
            .map_err(|_| std::io::Error::other("couldn't encrypt it"))?;
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Written whole then renamed, and nobody else's to read from the start.
        let tmp = file.with_extension("tmp");
        let _ = std::fs::remove_file(&tmp);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut out = options.open(&tmp)?;
        out.write_all(&nonce)?;
        out.write_all(&sealed)?;
        out.sync_all()?;
        std::fs::rename(&tmp, file)
    }

    pub fn read(file: &Path, machine: &[u8; 16], id: Id) -> Option<String> {
        let bytes = std::fs::read(file).ok()?;
        let (nonce, sealed) = bytes.split_at_checked(NONCE)?;
        let token = cipher(machine).decrypt(Nonce::from_slice(nonce), Payload { msg: sealed, aad: &id.0.to_le_bytes() }).ok()?;
        String::from_utf8(token).ok()
    }

    #[test]
    fn a_login_is_read_back_on_the_same_mac_only() {
        let file = std::env::temp_dir().join(format!("rustcord-login-{}", std::process::id())).join("login");
        write(&file, &[1; 16], Id(7), "old").unwrap();
        write(&file, &[1; 16], Id(7), "a token").unwrap();
        let bytes = std::fs::read(&file).unwrap();
        assert!(!bytes.windows(7).any(|w| w == b"a token"));
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(&file).unwrap()) & 0o777, 0o600);
        let found = [read(&file, &[1; 16], Id(7)), read(&file, &[2; 16], Id(7)), read(&file, &[1; 16], Id(8))];
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
        assert_eq!(found, [Some("a token".to_string()), None, None]);
    }
}

/// The saved token of this account.
pub fn token(id: Id) -> Option<String> {
    read_token(id).ok().flatten()
}

/// The saved token of this account: `Ok(None)` when the credential store
/// has none, `Err` when it couldn't be read just now (locked, or its service
/// not answering), which says nothing about whether the login is still there.
pub fn read_token(id: Id) -> Result<Option<String>, keyring::Error> {
    #[cfg(target_os = "macos")]
    if let Some(token) = login_file::path(id).zip(login_file::machine()).and_then(|(file, mac)| login_file::read(&file, &mac, id)) {
        return Ok(Some(token));
    }
    let entry = keyring::Entry::new(SERVICE, &entry_name(id))?;
    match entry.get_password() {
        Ok(token) => {
            // (Saved by a version that used the Keychain: that was the last time it is asked.)
            #[cfg(target_os = "macos")]
            store_token(id, &token);
            Ok(Some(token))
        }
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Keep this account's token for next time; false (and logged) when the OS
/// credential store won't keep it.
fn store_token(id: Id, token: &str) -> bool {
    #[cfg(target_os = "macos")]
    if let Some((file, mac)) = login_file::path(id).zip(login_file::machine()) {
        match login_file::write(&file, &mac, id, token) {
            Ok(()) => return true,
            Err(e) => log::warn!("accounts: couldn't write the login's file ({e}); keeping it in the Keychain"),
        }
    }
    match entry(&entry_name(id)).ok_or(keyring::Error::NoEntry).and_then(|e| e.set_password(token)) {
        Ok(()) => true,
        Err(e) => {
            log::warn!("accounts: couldn't keep the login in the OS credential store: {e}");
            false
        }
    }
}

/// How the log names a login: the first 8 hex digits of its SHA-256 (the
/// login page names the logins it sees the same way). Tells two logins apart
/// without the token being anywhere in the log.
pub fn token_tag(token: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(token.as_bytes())[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// Whose a token is: Discord's user tokens start with the account's ID in base64.
pub fn token_user(token: &str) -> Option<Id> {
    let first = token.split('.').next()?;
    let engines = [base64::engine::general_purpose::STANDARD_NO_PAD, base64::engine::general_purpose::URL_SAFE_NO_PAD];
    let bytes = engines.iter().find_map(|e| e.decode(first.trim_end_matches('=')).ok())?;
    std::str::from_utf8(&bytes).ok()?.parse().ok().map(Id)
}

impl Saved {
    /// The saved accounts. The first run after an update from a version with a
    /// single login takes that login over (see [`Saved::adopt_legacy`]).
    pub fn load() -> Self {
        let Some(dir) = crate::paths::config_dir() else { return Self::default() };
        match std::fs::read(dir.join(FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => Self::adopt_legacy(),
        }
    }

    /// Bring a single-login version's login, place and caches under its
    /// account. The old credential is left for that version to find again
    /// (it is removed when the account logs out).
    fn adopt_legacy() -> Self {
        let mut saved = Self::default();
        let Some(token) = entry(LEGACY_ENTRY).and_then(|e| e.get_password().ok()) else { return saved };
        let Some(id) = token_user(&token) else {
            log::warn!("accounts: the saved login isn't in a known form; log in again");
            return saved;
        };
        store_token(id, &token);
        if let (Some(old), Some(new)) = (crate::paths::config_dir(), config_folder(id)) {
            let _ = std::fs::create_dir_all(&new);
            for name in ["nav.json", "presence.json"] {
                let _ = std::fs::copy(old.join(name), new.join(name));
            }
        }
        crate::cache::adopt_legacy(id);
        saved.list.push(Account { id, ..Default::default() });
        saved.active = Some(id);
        saved.save();
        log::info!("accounts: took over the saved login");
        saved
    }

    pub fn save(&self) {
        let Some(dir) = crate::paths::config_dir() else { return };
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            // A name of this process's own: two windows may save at once.
            let tmp = dir.join(format!("accounts.{}.json.tmp", std::process::id()));
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, dir.join(FILE));
            }
        }
    }

    /// The accounts saved on disk, when the file is there.
    fn read_disk() -> Option<Self> {
        let dir = crate::paths::config_dir()?;
        let bytes = std::fs::read(dir.join(FILE)).ok()?;
        Some(serde_json::from_slice(&bytes).unwrap_or_default())
    }

    /// Take up what another window saved since this one last wrote: two
    /// windows share the file, so each change starts from the disk's copy.
    fn refresh(&mut self) {
        if let Some(disk) = Self::read_disk() {
            *self = disk;
        }
    }

    pub fn get(&self, id: Id) -> Option<&Account> {
        self.list.iter().find(|a| a.id == id)
    }

    pub fn is_full(&self) -> bool {
        self.list.len() >= MAX
    }

    /// A login for `id` (new or renewed) becomes the active account. False
    /// when the OS credential store wouldn't keep its token: the login then
    /// lasts only until RustCord closes.
    pub fn add(&mut self, id: Id, token: &str) -> bool {
        let kept = store_token(id, token);
        self.refresh();
        if self.get(id).is_none() {
            self.list.push(Account { id, ..Default::default() });
        }
        self.active = Some(id);
        self.save();
        kept
    }

    pub fn set_active(&mut self, id: Id) {
        self.refresh();
        if self.active != Some(id) {
            self.active = Some(id);
            self.save();
        }
    }

    /// Keep the switcher's names and avatar as READY has them now.
    pub fn update(&mut self, me: &User) {
        self.refresh();
        let Some(a) = self.list.iter_mut().find(|a| a.id == me.id) else { return };
        if a.username != me.username || a.global_name != me.global_name || a.avatar != me.avatar {
            a.username = me.username.clone();
            a.global_name = me.global_name.clone();
            a.avatar = me.avatar.clone();
            self.save();
        }
    }

    /// Every saved account, plus a single-login version's login if one is left.
    fn all_logins(&self) -> Vec<(Option<Id>, String)> {
        let mut out: Vec<(Option<Id>, String)> = self.list.iter().filter_map(|a| token(a.id).map(|t| (Some(a.id), t))).collect();
        if let Some(t) = entry(LEGACY_ENTRY).and_then(|e| e.get_password().ok()) {
            out.push((None, t));
        }
        out
    }

    /// Forget an account: its login, and everything kept for it here.
    pub fn forget(&mut self, id: Id) {
        if let Some(e) = entry(&entry_name(id)) {
            let _ = e.delete_credential();
        }
        // A single-login version's credential for the same account goes too.
        if let Some(e) = entry(LEGACY_ENTRY) {
            if e.get_password().ok().as_deref().and_then(token_user) == Some(id) {
                let _ = e.delete_credential();
            }
        }
        if let Some(dir) = config_folder(id) {
            crate::cache::remove_tree(&dir);
        }
        crate::cache::forget_account(id);
        self.refresh();
        self.list.retain(|a| a.id != id);
        if self.active == Some(id) {
            self.active = None;
        }
        self.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_names_its_account() {
        let id = "123456789012345678";
        let first = base64::engine::general_purpose::STANDARD_NO_PAD.encode(id);
        assert_eq!(token_user(&format!("{first}.Gx1y2z.signature")), Some(Id(123456789012345678)));
        assert_eq!(token_user("not-a-token"), None);
        assert_eq!(token_user(""), None);
    }
}
