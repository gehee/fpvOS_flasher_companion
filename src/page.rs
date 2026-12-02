//! Which flasher page this release of the app belongs to, from the flasher's
//! site rather than from the build: the site's pages workflow writes
//! companion/<release tag>.json for each page that names a Companion release,
//! that page's firmware/catalog.json with the page added:
//!   {"page": "https://gehee.github.io/fpvOS_flasher/preview1/", "releases": [...]}
//!   {"page": "...", "catalog": "https://gist..."}   (a page whose catalog lives in a gist)
//! so moving a page's tag to a commit that names this release moves the app to
//! that page, with the same binary. Without the file (no page names this
//! release, no network) the app falls back to the page its version names
//! (engine::FLASHER_URL), as before.

use crate::json::{self, Json};
use std::sync::OnceLock;

/// The flasher's site; every page is here or one folder down.
pub const SITE: &str = "https://gehee.github.io/fpvOS_flasher/";

/// This build's release tag, as the Companion workflow names it.
pub const RELEASE: &str = concat!("flasher-companion-v", env!("CARGO_PKG_VERSION"));

/// Where this release's file is.
pub fn file_url() -> String {
    format!("{SITE}companion/{RELEASE}.json")
}

/// What the site says about this release.
pub struct Found {
    /// The page, checked to be one of the site's.
    pub page: String,
    /// That page's catalog (or its pointer to one), as the page has it.
    pub catalog: Json,
}

impl Found {
    /// The URL the catalog's relative links resolve against: the page's own
    /// firmware/catalog.json, which this file is a copy of.
    pub fn catalog_url(&self) -> String {
        format!("{}firmware/catalog.json", self.page)
    }
}

/// A page of the flasher's site: the site itself or one folder of lower-case
/// letters and digits under it (preview/, preview1/). Nothing else is taken
/// from the file, so it cannot send the app to another catalog.
pub fn is_site_page(url: &str) -> bool {
    match url.strip_prefix(SITE) {
        Some("") => true,
        Some(rest) => rest
            .strip_suffix('/')
            .is_some_and(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())),
        None => false,
    }
}

/// Read the file's text.
pub fn parse(text: &str) -> Result<Found, String> {
    let catalog = json::parse(text).map_err(|e| format!("damaged: {e}"))?;
    let page = catalog.get("page").and_then(Json::str).ok_or("no page")?.to_string();
    if !is_site_page(&page) {
        return Err(format!("{page} is not a page of {SITE}"));
    }
    if catalog.get("releases").is_none() && catalog.get("catalog").is_none() {
        return Err("no catalog".into());
    }
    Ok(Found { page, catalog })
}

/// A URL on the flasher's site: SITE followed by a plain path (letters,
/// digits, '.', '_', '-', '+', '/'), no empty, '.' or '..' segment, no query,
/// fragment or escapes. The only addresses the app fetches from (install.rs's
/// download, this file); gehee.github.io serves other repositories too, so
/// the path is held under SITE.
pub fn on_site(url: &str) -> bool {
    let Some(path) = url.strip_prefix(SITE) else { return false };
    path.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-+/".contains(&b))
        && (path.is_empty() || path.split('/').enumerate().all(|(i, seg)| {
            let last = i == path.split('/').count() - 1;
            seg != "." && seg != ".." && (!seg.is_empty() || last)
        }))
}

/// A build told its page or catalog (FPVOS_FLASHER_URL, FPVOS_CATALOG_URL)
/// uses those, and asks the site nothing.
pub fn overridden() -> bool {
    option_env!("FPVOS_FLASHER_URL").is_some_and(|u| !u.is_empty())
        || option_env!("FPVOS_CATALOG_URL").is_some_and(|u| !u.is_empty())
}

static FOUND: OnceLock<Result<Found, String>> = OnceLock::new();

/// The site's answer, fetched once (blocking; a worker thread's call). Err
/// says why there is none, and the app then goes by its version.
pub fn found() -> Result<&'static Found, &'static str> {
    FOUND
        .get_or_init(|| {
            if overridden() {
                return Err("this build names its own page".into());
            }
            let url = file_url();
            // on the site, https only, no redirect followed
            let mut curl = std::process::Command::new("curl");
            let out = crate::engine::quiet(&mut curl)
                .args(["-fsS", "--proto", "=https", "--retry", "2", "--connect-timeout", "10", "--max-time", "30"])
                .arg(&url)
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .map_err(|e| format!("could not start curl: {e}"))?;
            if !out.status.success() {
                return Err(format!("{url} could not be read (no page names {RELEASE})"));
            }
            parse(&String::from_utf8_lossy(&out.stdout)).map_err(|e| format!("{url}: {e}"))
        })
        .as_ref()
        .map_err(String::as_str)
}

/// Ask the site in the background, so the page is known by the time a link
/// to it is shown.
pub fn start() {
    std::thread::spawn(|| {
        let _ = found();
    });
}

/// The flasher page, without waiting: the site's answer once it is in, the
/// page this version names until then (or without one).
pub fn flasher_url() -> String {
    match FOUND.get() {
        Some(Ok(f)) => f.page.clone(),
        _ => crate::engine::FLASHER_URL.to_string(),
    }
}

/// The flasher page, once the site has answered (blocking): for the
/// terminal, which prints it at the end.
pub fn flasher_url_now() -> String {
    let _ = found();
    flasher_url()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_sites_own_pages() {
        assert!(is_site_page("https://gehee.github.io/fpvOS_flasher/"));
        assert!(is_site_page("https://gehee.github.io/fpvOS_flasher/preview1/"));
        assert!(is_site_page("https://gehee.github.io/fpvOS_flasher/preview/"));
        for bad in [
            "https://gehee.github.io/fpvOS_flasher/preview1",
            "https://gehee.github.io/fpvOS_flasher/Preview/",
            "https://gehee.github.io/fpvOS_flasher/a/b/",
            "https://gehee.github.io/fpvOS_flasher/../x/",
            "https://gehee.github.io/fpvOS_flasher//",
            "https://gehee.github.io/fpvOS_flasher_evil/",
            "https://evil.example/fpvOS_flasher/",
            "http://gehee.github.io/fpvOS_flasher/",
        ] {
            assert!(!is_site_page(bad), "{bad}");
        }
    }

    #[test]
    fn only_the_sites_addresses() {
        for good in [
            "https://gehee.github.io/fpvOS_flasher/",
            "https://gehee.github.io/fpvOS_flasher/firmware/catalog.json",
            "https://gehee.github.io/fpvOS_flasher/preview1/firmware/catalog.json",
            "https://gehee.github.io/fpvOS_flasher/preview1/firmware/2026.12.beta1/fpvos-p1-aio.fwu",
            "https://gehee.github.io/fpvOS_flasher/companion/flasher-companion-v0.1.2-preview1.json",
        ] {
            assert!(on_site(good), "{good}");
        }
        for bad in [
            "https://gist.githubusercontent.com/gehee/x/raw/catalog.json",
            "https://github.com/gehee/fpvOS/releases/download/v1/a.fwu",
            "https://gehee.github.io/other/firmware/catalog.json",
            "https://gehee.github.io/fpvOS_flasher_x/catalog.json",
            "https://gehee.github.io/fpvOS_flasher/../other/a.fwu",
            "https://gehee.github.io/fpvOS_flasher/firmware/../../other/a.fwu",
            "https://gehee.github.io/fpvOS_flasher/./a",
            "https://gehee.github.io/fpvOS_flasher//evil.example/a",
            "https://gehee.github.io/fpvOS_flasher/%2e%2e/a",
            "https://gehee.github.io/fpvOS_flasher/a?x=https://evil",
            "https://gehee.github.io/fpvOS_flasher/a#x",
            "https://gehee.github.io/fpvOS_flasher/a\\..\\b",
            "http://gehee.github.io/fpvOS_flasher/firmware/catalog.json",
            "https://gehee.github.io.evil.example/fpvOS_flasher/",
        ] {
            assert!(!on_site(bad), "{bad}");
        }
    }

    #[test]
    fn a_pages_catalog_with_its_page() {
        let f = parse(r#"{"page":"https://gehee.github.io/fpvOS_flasher/preview1/","catalog":"https://gist.githubusercontent.com/gehee/x/raw/catalog.json"}"#).unwrap();
        assert_eq!(f.page, "https://gehee.github.io/fpvOS_flasher/preview1/");
        assert_eq!(f.catalog_url(), "https://gehee.github.io/fpvOS_flasher/preview1/firmware/catalog.json");
        assert_eq!(
            crate::install::catalog_pointer(&f.catalog, &f.catalog_url()).as_deref(),
            Some("https://gist.githubusercontent.com/gehee/x/raw/catalog.json")
        );
        let f = parse(r#"{"page":"https://gehee.github.io/fpvOS_flasher/","releases":[]}"#).unwrap();
        assert_eq!(f.catalog_url(), "https://gehee.github.io/fpvOS_flasher/firmware/catalog.json");
    }

    #[test]
    fn a_page_hosted_catalogs_images_are_on_the_site() {
        // as pages.yml makes it from tools/preview1-firmware.json
        let f = parse(r#"{"page":"https://gehee.github.io/fpvOS_flasher/preview1/","releases":[{"release":"2026.12.beta1-fe529882","images":[
            {"devices":["fpvos-p1-air"],"file":"2026.12.beta1-fe529882/fpvos-p1-air/fpvos.fwu","name":"fpvos.fwu","size":8626219,"md5":"c0763d6f70f623a822a8308fd1d16f08"}]}]}"#)
        .unwrap();
        let t = crate::install::target("p1-air").unwrap();
        let r = crate::install::pick_release(&f.catalog, &f.catalog_url(), t, None).unwrap();
        assert_eq!(r.url, "https://gehee.github.io/fpvOS_flasher/preview1/firmware/2026.12.beta1-fe529882/fpvos-p1-air/fpvos.fwu");
        assert!(on_site(&r.url));
    }

    #[test]
    fn refuses_a_file_that_points_elsewhere() {
        assert!(parse(r#"{"page":"https://evil.example/","releases":[]}"#).is_err());
        assert!(parse(r#"{"releases":[]}"#).is_err());
        assert!(parse(r#"{"page":"https://gehee.github.io/fpvOS_flasher/"}"#).is_err());
        assert!(parse("not json").is_err());
    }

    #[test]
    fn the_release_tag_is_the_workflows() {
        assert_eq!(RELEASE, format!("flasher-companion-v{}", env!("CARGO_PKG_VERSION")));
        assert!(file_url().starts_with("https://gehee.github.io/fpvOS_flasher/companion/flasher-companion-v"));
    }
}

#[cfg(test)]
mod live {
    /// What the real site says about this release (network).
    #[test]
    #[ignore = "reads the flasher's site"]
    fn the_sites_answer() {
        match super::found() {
            Ok(f) => println!("page {} catalog {}", f.page, f.catalog_url()),
            Err(e) => println!("none: {e}; falls back to {}", crate::engine::FLASHER_URL),
        }
    }
}
