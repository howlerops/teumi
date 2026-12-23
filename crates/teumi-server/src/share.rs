//! `/share`: publishes the conversation, or a page from the project, on the
//! bridge.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pulldown_cmark::{html, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd};
use teumi_core::SessionId;
use teumi_protocol::Payload;

use crate::dispatch::ServerState;
use crate::rc::Page;

/// The largest page the bridge takes.
const PAGE_BYTES: u64 = 1024 * 1024;
/// Bytes of plain text sent along, for a bridge that shows nothing else.
const TEXT_BYTES: usize = 80 * 1024;
/// What such a bridge shows for a page that is not text.
const OLD_BRIDGE: &str =
    "This page needs a newer bridge: deploy cloud/bridge again, then share it once more.";

/// How a shared Markdown page looks.
const STYLE: &str = "\
:root{color-scheme:light dark}\
body{font:16px/1.6 system-ui,sans-serif;max-width:46rem;margin:2.5rem auto;padding:0 1.2rem}\
h1,h2,h3{line-height:1.25;margin:1.8em 0 .5em}h1{margin-top:0}\
a{color:light-dark(#0b57d0,#8ab4f8)}\
pre,code{font:.875em/1.5 ui-monospace,monospace;background:light-dark(#f3f4f6,#22262e);border-radius:4px}\
code{padding:.1em .3em}pre{padding:.8em 1em;overflow-x:auto}pre code{padding:0}\
table{border-collapse:collapse;display:block;overflow-x:auto}\
th,td{border:1px solid light-dark(#d0d7de,#3a404a);padding:.4em .7em;text-align:left;vertical-align:top}\
blockquote{margin:1em 0;padding-left:1em;border-left:3px solid light-dark(#d0d7de,#3a404a)}\
img{max-width:100%}";

/// Publish the conversation, as the client shows it.
pub(crate) async fn transcript(
    state: &Arc<ServerState>,
    session: SessionId,
    title: String,
    text: String,
) -> Result<Payload, String> {
    let page = Page {
        html: render(&title, &text),
        title,
        text,
        id: None,
    };
    let url = publish(state, session, page).await?.0;
    Ok(Payload::PagePublished { url, note: None })
}

/// Publish the file at `raw`, a page the agent made. Shared again in the same
/// session it keeps its link.
pub(crate) async fn file(
    state: &Arc<ServerState>,
    session: SessionId,
    raw: &str,
) -> Result<Payload, String> {
    let dir = crate::side::known(state, session).await?.working_dir();
    let path = inside(&dir, raw)?;
    let source = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {raw}: {e}"))?;
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    let (mut page, missing) = match kind(&path) {
        Some(Kind::Html) => {
            let page = Page {
                title: html_title(&source).unwrap_or_else(|| name.to_string()),
                text: OLD_BRIDGE.to_string(),
                html: source,
                id: None,
            };
            let missing = elsewhere(&page.html);
            (page, missing)
        }
        Some(Kind::Text) => {
            let title = markdown_title(&source).unwrap_or_else(|| name.to_string());
            let page = Page {
                html: render(&title, &source),
                title,
                text: source,
                id: None,
            };
            (page, None)
        }
        None => {
            return Err(format!(
                "{raw}: only .html, .md and .txt files can be shared"
            ))
        }
    };
    let key = (session, path);
    page.id = crate::hub::lock(&state.shared_pages).get(&key).cloned();
    let (url, designed) = publish(state, session, page).await?;
    if let Some((_, id)) = url.rsplit_once("/p/") {
        crate::hub::lock(&state.shared_pages).insert(key, id.to_string());
    }
    let note = if designed {
        missing.map(|first| {
            format!("it loads `{first}` from elsewhere, which a shared page cannot: put it into the file")
        })
    } else {
        Some(
            "this bridge is older than Teumi and shows plain text only: deploy cloud/bridge again"
                .into(),
        )
    };
    Ok(Payload::PagePublished { url, note })
}

/// The page's address, and whether the bridge shows it as designed.
async fn publish(
    state: &Arc<ServerState>,
    session: SessionId,
    mut page: Page,
) -> Result<(String, bool), String> {
    let bridge = state
        .bridge_base
        .clone()
        .ok_or("no bridge yet: put its address into config.toml (`[cloud]`, `bridge = \"wss://...\"`) and restart")?;
    let key = match crate::rc::share_key_for(state, &session) {
        Some(key) => key,
        // The bridge files a page under the session's share key, as a tunnel's.
        None => {
            let key = crate::rc::share_key();
            crate::hub::lock(&state.rc_keys).insert(session, key.clone());
            key
        }
    };
    let cut = page.text.floor_char_boundary(TEXT_BYTES);
    page.text.truncate(cut);
    crate::rc::publish_page(&bridge, &key, session, &page)
        .await
        .map_err(|e| e.to_string())
}

enum Kind {
    Html,
    Text,
}

fn kind(path: &Path) -> Option<Kind> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "html" | "htm" => Some(Kind::Html),
        "md" | "markdown" | "txt" => Some(Kind::Text),
        _ => None,
    }
}

/// The file `raw` names, which has to be a plain file of the project: no link
/// out of it, nothing hidden.
fn inside(dir: &Path, raw: &str) -> Result<PathBuf, String> {
    let dir = dir.canonicalize().map_err(|e| e.to_string())?;
    let path = dir
        .join(raw)
        .canonicalize()
        .map_err(|e| format!("cannot read {raw}: {e}"))?;
    let own = path
        .strip_prefix(&dir)
        .map_err(|_| format!("{raw} is outside this project"))?;
    if own
        .components()
        .any(|part| part.as_os_str().to_string_lossy().starts_with('.'))
    {
        return Err(format!("{raw} is hidden, so it is not shared"));
    }
    let meta = path.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err(format!("{raw} is no file"));
    }
    if meta.len() > PAGE_BYTES {
        return Err(format!("{raw} is too large to share (1 MB at most)"));
    }
    Ok(path)
}

/// Markdown as a page of its own. Tags in the text show as text.
fn render(title: &str, markdown: &str) -> String {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES;
    let events = Parser::new_ext(markdown, options).map(|event| match event {
        Event::Html(text) | Event::InlineHtml(text) => Event::Text(text),
        Event::Start(Tag::HtmlBlock) => Event::Start(Tag::Paragraph),
        Event::End(TagEnd::HtmlBlock) => Event::End(TagEnd::Paragraph),
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Link {
            dest_url: web_link(link_type, dest_url),
            link_type,
            title,
            id,
        }),
        event => event,
    });
    let mut body = String::new();
    html::push_html(&mut body, events);
    let mut name = String::new();
    html::push_html(&mut name, std::iter::once(Event::Text(title.into())));
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{name}</title><style>{STYLE}</style></head><body>{body}</body></html>"
    )
}

fn web_link(kind: LinkType, url: CowStr<'_>) -> CowStr<'_> {
    let web = ["https://", "http://", "mailto:", "#"];
    if kind == LinkType::Email || web.iter().any(|start| url.starts_with(start)) {
        url
    } else {
        CowStr::Borrowed("#")
    }
}

/// The first heading.
fn markdown_title(text: &str) -> Option<String> {
    let line = text.lines().find_map(|line| line.strip_prefix("# "))?;
    Some(line.trim().to_string()).filter(|title| !title.is_empty())
}

fn html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let start = start + lower[start..].find('>')? + 1;
    let end = start + lower[start..].find("</title")?;
    let title = html[start..end].split_whitespace().collect::<Vec<_>>();
    let title = title.join(" ").replace("&amp;", "&");
    (!title.is_empty()).then_some(title)
}

/// The first thing the page loads that is not in the file: a script, a style
/// sheet, a picture.
fn elsewhere(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let tags = ["<script", "<img", "<link", "<video", "<audio", "<iframe"];
    for (at, _) in lower.match_indices('<') {
        let tag = &lower[at..];
        if !tags.iter().any(|name| tag.starts_with(name)) {
            continue;
        }
        let end = at + tag.find('>').unwrap_or(tag.len());
        // Links that load nothing.
        if tag.starts_with("<link") && !lower[at..end].contains("stylesheet") {
            continue;
        }
        for name in ["src=", "href="] {
            let Some(from) = lower[at..end].find(name) else {
                continue;
            };
            let value = html[at + from + name.len()..end].trim_start_matches(['"', '\'']);
            let value = value
                .split(['"', '\'', ' ', '>'])
                .next()
                .unwrap_or_default();
            if !value.is_empty()
                && !["data:", "blob:", "#"]
                    .iter()
                    .any(|own| value.starts_with(own))
            {
                return Some(value.chars().take(80).collect());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_becomes_a_page_and_its_tags_stay_text() {
        let page = render(
            "a <b>",
            "# Hi\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n<script>x()</script>\n\n[y](javascript:x) [z](https://z.org)",
        );
        assert!(page.contains("<title>a &lt;b&gt;</title>") && page.contains("<td>1</td>"));
        assert!(!page.contains("<script>") && page.contains("&lt;script&gt;"));
        assert!(!page.contains("javascript:") && page.contains("https://z.org"));
    }

    #[test]
    fn only_the_projects_own_plain_files_are_shared() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        std::fs::create_dir_all(dir.join(".secret")).unwrap();
        for name in ["p/a.html", "p/.env", "p/.secret/a.md", "b.md"] {
            std::fs::write(root.path().join(name), "x").unwrap();
        }
        assert!(inside(&dir, "a.html").is_ok());
        for name in [".env", ".secret/a.md", "../b.md", "none.md", "."] {
            assert!(inside(&dir, name).is_err(), "{name}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.path().join("b.md"), dir.join("c.md")).unwrap();
            assert!(inside(&dir, "c.md").is_err());
        }
    }

    #[test]
    fn a_page_says_what_it_loads_from_elsewhere() {
        let own = "<title>\n My\n page </title><link rel=icon href=/x><img src=\"data:image/png;base64,AA\"><a href=\"https://x.org\">x</a><script>let a = 1 < 2;</script>";
        assert_eq!(html_title(own).as_deref(), Some("My page"));
        assert_eq!(elsewhere(own), None);
        let cdn = format!("{own}<script src='https://cdn.x/chart.js'></script>");
        assert_eq!(elsewhere(&cdn).as_deref(), Some("https://cdn.x/chart.js"));
        assert_eq!(elsewhere("<IMG SRC=a.png>").as_deref(), Some("a.png"));
    }
}
