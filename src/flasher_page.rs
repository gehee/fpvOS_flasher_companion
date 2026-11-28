// The flasher page a build belongs to, from its version's pre-release part
// (CARGO_PKG_VERSION_PRE). Included by build.rs, which hands it to the app as
// FPVOS_DEFAULT_FLASHER_URL (engine.rs FLASHER_URL), and by engine.rs's tests.
//   ""                          a release: the live page
//   "preview1", "preview1.2"    a test page's build (a second one): /preview1/
//   anything else, "alpha2"     the preview page, /preview/
#[allow(dead_code)]
fn flasher_page_url(pre: &str) -> String {
    const BASE: &str = "https://gehee.github.io/fpvOS_flasher/";
    let page = pre.split('.').next().unwrap_or("");
    let numbered = page.len() > 7 && page.starts_with("preview") && page[7..].chars().all(|c| c.is_ascii_digit());
    match pre {
        "" => BASE.to_string(),
        _ if numbered => format!("{BASE}{page}/"),
        _ => format!("{BASE}preview/"),
    }
}
