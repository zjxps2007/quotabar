//! Credential changes are committed on the monitor's owner thread. Revoking a
//! pending rotation before replacing its vault entry keeps old replies from being saved.
use super::{Error, Settings, guid};
use crate::{
    credentials::{self, Platform, Provider},
    files, vault,
};
use std::{
    io,
    path::{Component, Path, PathBuf, Prefix},
};
use uuid::Uuid;
use zeroize::Zeroizing;

fn vault_error(_: io::Error) -> Error {
    Error::Io(io::Error::other(
        "인증 파일을 보호하거나 열 수 없습니다. 다시 연결하세요.",
    ))
}

fn is_drive_path(path: &Path) -> bool {
    path.is_absolute()
        && matches!(
            path.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_))
        )
}

fn source_path(path: &str) -> Result<PathBuf, Error> {
    let invalid = || Error::Usage("path", "Windows 로컬 파일을 선택하세요.");
    if !is_drive_path(Path::new(path)) {
        return Err(invalid());
    }
    let absolute = std::path::absolute(path)?;
    if !is_drive_path(&absolute) {
        return Err(invalid());
    }
    Ok(absolute)
}

fn read_source(path: &Path) -> Result<Zeroizing<Vec<u8>>, Error> {
    files::reject_links(path)
        .map_err(|e| Error::File(e, "앱 데이터 경로에 링크를 사용할 수 없습니다."))?;
    files::read_file(path, vault::MAX_SIZE)
        .map(Zeroizing::new)
        .map_err(|e| Error::File(e, "파일을 읽을 수 없거나 크기 제한을 초과했습니다."))
}

pub enum Source<'a> {
    File { provider: Provider, path: &'a str },
    CodexLogin(&'a [u8]),
}

pub fn connect(
    root: &Path,
    mut settings: Settings,
    source: Source<'_>,
    replacing: Option<&str>,
    revoke: impl FnOnce(Uuid) -> Result<(), Error>,
) -> Result<Vec<u8>, Error> {
    let imported;
    let (provider, path, managed, credential) = match source {
        Source::File {
            provider: Provider::Claude,
            ..
        } => {
            return Err(Error::Usage(
                "provider",
                "Claude는 설정 폴더의 status line으로 연결하세요.",
            ));
        }
        Source::File { provider, path } => {
            let path = source_path(path)?;
            imported = read_source(&path)?;
            (
                provider,
                path.to_string_lossy().into_owned(),
                false,
                imported.as_slice(),
            )
        }
        Source::CodexLogin(bytes) => (Provider::Codex, String::new(), true, bytes),
    };
    let parsed =
        credentials::parse(credential, provider, Platform::Windows).map_err(Error::Credential)?;
    let (id, existing) = if let Some(target) = replacing {
        let account = settings
            .accounts
            .iter_mut()
            .find(|account| account.id == target)
            .ok_or(Error::Usage(
                "missing_account",
                "삭제된 계정입니다. 새 계정으로 연결하세요.",
            ))?;
        if account.provider != provider || account.identity != parsed.identity {
            let message = if account.provider == Provider::Gemini
                && account.identity.starts_with("gemini:credential:")
            {
                "새 파일이 기존 Gemini 계정의 로그인 정보인지 확인할 수 없습니다. 갱신한 기존 파일을 사용하거나 새 계정으로 연결하세요."
            } else {
                "선택한 계정과 로그인한 계정이 다릅니다. 같은 계정으로 다시 로그인하세요."
            };
            return Err(Error::Usage("account_mismatch", message));
        }
        account.source_path = Some(path);
        account.app_managed_login = managed;
        (guid(target)?, true)
    } else {
        let existing = settings.connect(
            provider,
            parsed.label.clone(),
            parsed.identity.clone(),
            path,
            managed,
        )?;
        let account = settings
            .accounts
            .last()
            .expect("connect appends the account");
        (guid(&account.id)?, existing)
    };
    let directory = root.join("Credentials");
    revoke(id)?;
    let previous = if existing {
        vault::load(&directory, id).map_err(vault_error)?
    } else {
        None
    };
    vault::save(&directory, id, credential).map_err(vault_error)?;
    match settings.save(root) {
        Ok(settings) => Ok(settings),
        Err(error) => {
            match previous {
                Some(bytes) => vault::save(&directory, id, &bytes).map_err(vault_error)?,
                None => vault::delete(&directory, id).map_err(vault_error)?,
            }
            Err(error)
        }
    }
}

pub fn imported(
    root: &Path,
    id: Uuid,
    provider: Provider,
    path: &str,
    identity: &str,
) -> Result<Zeroizing<Vec<u8>>, Error> {
    let directory = root.join("Credentials");
    // An empty source denotes a vault-only account.
    let source = (!path.is_empty()).then(|| source_path(path)).transpose()?;
    let file = source.filter(|path| path.is_file());
    let bytes = if let Some(path) = &file {
        read_source(path)?
    } else {
        vault::load(&directory, id)
            .map_err(vault_error)?
            .ok_or(Error::Usage(
                "missing_credentials",
                "로그인 파일을 다시 연결하세요.",
            ))?
    };
    let parsed =
        credentials::parse(&bytes, provider, Platform::Windows).map_err(Error::Credential)?;
    if parsed.identity != identity {
        return Err(Error::Usage(
            "account_mismatch",
            if file.is_some() {
                "CLI에 다른 계정이 로그인되어 있습니다. 기존 계정과 섞지 않으려면 다시 연결하세요."
            } else {
                "인증 계정이 일치하지 않습니다."
            },
        ));
    }
    if file.is_some() {
        vault::save(&directory, id, &bytes).map_err(vault_error)?;
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn credential_paths_require_a_rooted_drive_before_normalization() {
        for path in [
            r"\\server\share\auth.json",
            "//server/share/auth.json",
            r"\/server\share/auth.json",
            r"/\server/share\auth.json",
            r"\\?\UNC\server\share\auth.json",
            "//?/UNC/server/share/auth.json",
            r"\\.\C:\auth.json",
            r"\\?\C:\auth.json",
            r"C:auth.json",
            r"\auth.json",
            "auth.json",
            "",
        ] {
            assert!(!is_drive_path(Path::new(path)), "{path}");
        }
        for path in [r"C:\Users\test\auth.json", "D:/test/auth.json"] {
            assert!(source_path(path).is_ok(), "{path}");
        }
    }

    #[test]
    fn managed_login_revokes_pending_rotation_before_replacing_the_saved_credential() {
        let root = std::env::temp_dir().join(format!("quotabar-managed-login-{}", Uuid::new_v4()));
        crate::files::ensure_private_directory(&root).unwrap();
        let directory = root.join("Credentials");
        let login = br#"{"access_token":"old","account_id":"a","user_id":"u"}"#;
        let rotated = br#"{"access_token":"new","account_id":"a","user_id":"u"}"#;
        let first = connect(
            &root,
            Settings::default(),
            Source::CodexLogin(login),
            None,
            |id| {
                assert!(vault::load(&directory, id).unwrap().is_none());
                Ok(())
            },
        )
        .unwrap();
        let mut settings = Settings::read(&first).unwrap();
        let id = guid(&settings.accounts[0].id).unwrap();
        settings
            .edit(&id.to_string(), "내 계정", false, false)
            .unwrap();
        settings
            .connect(
                Provider::Codex,
                "다른 계정".into(),
                "codex:account:other:user:u".into(),
                String::new(),
                true,
            )
            .unwrap();
        settings.save(&root).unwrap();
        let target = id.to_string();
        let other = br#"{"access_token":"other","account_id":"other","user_id":"u"}"#;
        let rejected = connect(
            &root,
            settings.clone(),
            Source::CodexLogin(other),
            Some(&target),
            |_| panic!("A mismatched login must not revoke the selected account"),
        );
        assert!(matches!(rejected, Err(Error::Usage("account_mismatch", _))));
        let deleted = Uuid::new_v4().to_string();
        assert!(matches!(
            connect(
                &root,
                settings.clone(),
                Source::CodexLogin(rotated),
                Some(&deleted),
                |_| { panic!("A deleted account must not be recreated") }
            ),
            Err(Error::Usage("missing_account", _))
        ));
        let revoke = |candidate| {
            assert_eq!(candidate, id);
            assert_eq!(
                vault::load(&directory, id).unwrap().unwrap().as_slice(),
                login
            );
        };
        let aborted = connect(
            &root,
            Settings::load(&root).unwrap(),
            Source::CodexLogin(rotated),
            Some(&target),
            |id| {
                revoke(id);
                Err(Error::Usage("cancelled", "cancelled"))
            },
        );
        assert!(matches!(aborted, Err(Error::Usage("cancelled", _))));
        let current = connect(
            &root,
            settings,
            Source::CodexLogin(rotated),
            Some(&target),
            |id| {
                revoke(id);
                Ok(())
            },
        )
        .unwrap();
        let state = Settings::read(&current).unwrap();
        let [account, other_account] = state.accounts.as_slice() else {
            panic!("unexpected account count")
        };
        assert_eq!(account.id, id.to_string());
        assert_eq!(other_account.name, "다른 계정");
        assert_eq!(account.name, "내 계정");
        assert!(account.app_managed_login && !account.enabled && !account.show_in_tray);
        assert_eq!(account.source_path.as_deref(), Some(""));
        assert_eq!(
            vault::load(&directory, id).unwrap().unwrap().as_slice(),
            rotated
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn importing_a_new_gemini_file_only_updates_the_selected_identity() {
        let root = std::env::temp_dir().join(format!("quotabar-gemini-relogin-{}", Uuid::new_v4()));
        crate::files::ensure_private_directory(&root).unwrap();
        let old_path = root.join("old.json");
        let new_path = root.join("new.json");
        let old = br#"{"access_token":"old","email":"mine@example.test"}"#;
        let new = br#"{"access_token":"new","email":"mine@example.test"}"#;
        let other = br#"{"access_token":"other","email":"other@example.test"}"#;
        fs::write(&old_path, old).unwrap();
        let source = |path| Source::File {
            provider: Provider::Gemini,
            path,
        };
        let saved = connect(
            &root,
            Settings::default(),
            source(old_path.to_str().unwrap()),
            None,
            |_| Ok(()),
        )
        .unwrap();
        let settings = Settings::read(&saved).unwrap();
        let target = &settings.accounts[0].id;
        let id = guid(target).unwrap();
        let directory = root.join("Credentials");
        let refresh = |path: &str| {
            imported(
                &root,
                id,
                Provider::Gemini,
                path,
                &settings.accounts[0].identity,
            )
        };
        assert_eq!(refresh("").unwrap().as_slice(), old);
        assert_eq!(refresh(old_path.to_str().unwrap()).unwrap().as_slice(), old);
        assert!(matches!(
            refresh("relative.json"),
            Err(Error::Usage("path", _))
        ));
        fs::write(&new_path, other).unwrap();
        let file = source(new_path.to_str().unwrap());
        let attempt = connect(&root, settings.clone(), file, Some(target), |_| Ok(()));
        assert!(matches!(attempt, Err(Error::Usage("account_mismatch", _))));
        assert_eq!(
            vault::load(&directory, id).unwrap().unwrap().as_slice(),
            old
        );
        fs::write(&new_path, new).unwrap();
        let saved = connect(
            &root,
            settings.clone(),
            source(new_path.to_str().unwrap()),
            Some(target),
            |_| Ok(()),
        )
        .unwrap();
        let next = Settings::read(&saved).unwrap();
        assert_eq!(next.accounts.len(), 1);
        assert_eq!(&next.accounts[0].id, target);
        assert_eq!(next.accounts[0].source_path.as_deref(), new_path.to_str());
        assert_eq!(
            vault::load(&directory, id).unwrap().unwrap().as_slice(),
            new
        );
        fs::remove_dir_all(root).unwrap();
    }
}
