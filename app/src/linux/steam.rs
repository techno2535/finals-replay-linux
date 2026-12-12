//! Finding the game's Proton prefix: the Steam libraries on this machine and
//! the `AppData/Local` folder inside the game's `compatdata`.

use std::path::{Path, PathBuf};

/// THE FINALS on Steam.
pub const APP_ID: u32 = 2073850;

/// The game's `AppData/Local` inside a Steam library, relative to the library root.
fn local_data_in(library: &Path) -> PathBuf {
    library.join("steamapps/compatdata").join(APP_ID.to_string()).join("pfx/drive_c/users/steamuser/AppData/Local")
}

/// Steam installs that can hold the library list: the usual native one, its
/// legacy symlink, and the Flatpak one.
fn steam_roots(home: &Path) -> Vec<PathBuf> {
    let mut roots = vec![home.join(".local/share/Steam"), home.join(".steam/steam"), home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam")];
    // Steam follows XDG_DATA_HOME when it is set to something unusual.
    if let Some(data) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
        roots.push(data.join("Steam"));
    }
    roots
}

/// Every library root to look in: each Steam install itself plus every
/// library listed in its `libraryfolders.vdf`, without duplicates.
fn library_roots(home: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut add = |p: PathBuf| {
        // `~/.steam/steam` is a symlink to the same install as `~/.local/share/Steam`.
        let p = std::fs::canonicalize(&p).unwrap_or(p);
        if !out.contains(&p) {
            out.push(p);
        }
    };
    for root in steam_roots(home) {
        if !root.is_dir() {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) {
            for lib in parse_library_folders(&text) {
                add(lib);
            }
        }
        add(root);
    }
    out
}

/// The game's `AppData/Local` in the first library that has its prefix.
pub fn game_local_data_dir() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    library_roots(&home).iter().map(|l| local_data_in(l)).find(|p| p.is_dir())
}

/// Splits Valve's text KeyValues format into quoted strings and braces.
/// `\\`, `\"` and the other backslash escapes inside strings are resolved;
/// `//` comments are skipped.
fn tokens(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' => out.push(Token::Open),
            '}' => out.push(Token::Close),
            '"' => {
                let mut s = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some('n') => s.push('\n'),
                            Some('t') => s.push('\t'),
                            Some(other) => s.push(other),
                            None => break,
                        },
                        c => s.push(c),
                    }
                }
                out.push(Token::Str(s));
            }
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[derive(Debug, PartialEq)]
enum Token {
    Str(String),
    Open,
    Close,
}

/// The library paths in a `libraryfolders.vdf`. Current files hold one block
/// per library with a `"path"` entry; the pre-2021 format listed paths as
/// `"1" "/mnt/games"` next to non-path entries like `"TimeNextStatsReport"`.
fn parse_library_folders(text: &str) -> Vec<PathBuf> {
    let toks = tokens(text);
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    while i < toks.len() {
        match (&toks[i], toks.get(i + 1)) {
            (Token::Open, _) => depth += 1,
            (Token::Close, _) => depth = depth.saturating_sub(1),
            (Token::Str(key), Some(Token::Str(value))) => {
                let new_style = depth == 2 && key.eq_ignore_ascii_case("path");
                let old_style = depth == 1 && !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit());
                if (new_style || old_style) && Path::new(value).is_absolute() {
                    out.push(PathBuf::from(value));
                }
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEW: &str = r#"
"libraryfolders"
{
	"0"
	{
		"path"		"/home/u/.local/share/Steam"
		"label"		""
		"apps"
		{
			"2073850"		"99531199699"
		}
	}
	"1"
	{
		"path"		"/mnt/games/SteamLibrary"
		"apps"
		{
			"228980"		"157818239"
		}
	}
	"2"
	{
		"path"		"/mnt/with \"quote\"/and\\slash"
	}
}
"#;

    #[test]
    fn current_format_lists_every_library_path_but_not_app_entries() {
        assert_eq!(
            parse_library_folders(NEW),
            [
                PathBuf::from("/home/u/.local/share/Steam"),
                PathBuf::from("/mnt/games/SteamLibrary"),
                PathBuf::from("/mnt/with \"quote\"/and\\slash"),
            ]
        );
    }

    #[test]
    fn legacy_format_lists_numbered_paths_only() {
        let old = "\"LibraryFolders\"\n{\n\t\"TimeNextStatsReport\"\t\"1600000000\"\n\t\"ContentStatsID\"\t\"-123\"\n\t\"1\"\t\"/mnt/old\"\n}\n";
        assert_eq!(parse_library_folders(old), [PathBuf::from("/mnt/old")]);
    }

    #[test]
    fn garbage_and_comments_give_nothing() {
        assert!(parse_library_folders("").is_empty());
        assert!(parse_library_folders("\"libraryfolders\" { // nothing\n").is_empty());
        assert!(parse_library_folders("\"unterminated").is_empty());
    }

    #[test]
    fn prefix_path_is_inside_compatdata() {
        let p = local_data_in(Path::new("/lib"));
        assert_eq!(p, Path::new("/lib/steamapps/compatdata/2073850/pfx/drive_c/users/steamuser/AppData/Local"));
    }

    #[test]
    fn libraries_are_found_through_steam_roots_and_deduplicated() {
        let home = std::env::temp_dir().join(format!("frl-steam-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let steam = home.join(".local/share/Steam");
        let other = home.join("games");
        std::fs::create_dir_all(steam.join("steamapps")).expect("mkdir");
        std::fs::create_dir_all(&other).expect("mkdir");
        let vdf = format!("\"libraryfolders\"\n{{\n\"0\"\n{{\n\"path\" \"{}\"\n}}\n\"1\"\n{{\n\"path\" \"{}\"\n}}\n}}\n", steam.display(), other.display());
        std::fs::write(steam.join("steamapps/libraryfolders.vdf"), vdf).expect("write");
        std::fs::create_dir_all(home.join(".steam")).expect("mkdir");
        std::os::unix::fs::symlink(&steam, home.join(".steam/steam")).expect("symlink");

        let libs = library_roots(&home);
        let canon = |p: &Path| std::fs::canonicalize(p).expect("canon");
        assert!(libs.contains(&canon(&other)), "{libs:?}");
        assert_eq!(libs.iter().filter(|l| **l == canon(&steam)).count(), 1, "{libs:?}");
        let _ = std::fs::remove_dir_all(&home);
    }
}
