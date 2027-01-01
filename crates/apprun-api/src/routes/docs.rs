//! The documentation page, made from the repository's markdown files. It needs
//! no sign-in, so it also helps while AppRun is being set up.
use axum::{response::Html, routing::get, Router};
use pulldown_cmark::{html, CowStr, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::{collections::HashMap, fmt::Write, sync::LazyLock};

struct Guide {
    path: &'static str,
    /// As other markdown files link to it.
    file: &'static str,
    name: &'static str,
    markdown: &'static str,
}
const GUIDES: [Guide; 2] = [
    Guide {
        path: "/docs",
        file: "DOCUMENTATION.md",
        name: "Guide",
        markdown: include_str!("../../../../DOCUMENTATION.md"),
    },
    Guide {
        path: "/docs/dockerfiles",
        file: "docs/dockerfiles.md",
        name: "Starter Dockerfiles",
        markdown: include_str!("../../../../docs/dockerfiles.md"),
    },
];

static PAGES: LazyLock<Vec<String>> = LazyLock::new(|| GUIDES.iter().map(page).collect());

pub fn router<S: Clone + Send + Sync + 'static>() -> Router<S> {
    let mut router = Router::new();
    for (i, guide) in GUIDES.iter().enumerate() {
        router = router.route(guide.path, get(move || async move { Html(PAGES[i].as_str()) }));
    }
    router
}

/// The same anchor GitHub gives a heading, so links work in both places.
fn anchor(title: &str) -> String {
    title
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Links between guides lead to their pages here.
fn link(url: CowStr<'static>) -> CowStr<'static> {
    let (file, place) = url.split_once('#').map_or((&*url, None), |(file, place)| (file, Some(place)));
    match GUIDES.iter().find(|guide| guide.file == file) {
        Some(guide) => place.map_or(guide.path.into(), |place| format!("{}#{place}", guide.path).into()),
        None => url,
    }
}

/// The body, and its headings as level, anchor and title.
fn render(markdown: &'static str) -> (String, Vec<(HeadingLevel, String, String)>) {
    let mut events: Vec<Event<'static>> = vec![];
    let mut contents = vec![];
    let mut used: HashMap<String, usize> = HashMap::new();
    let mut heading: Option<(usize, String)> = None;
    for event in Parser::new_ext(markdown, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH) {
        if let (Some((_, title)), Event::Text(text) | Event::Code(text)) = (&mut heading, &event) {
            title.push_str(text);
        }
        match event {
            Event::Start(Tag::Heading { .. }) => {
                heading = Some((events.len(), String::new()));
                events.push(event);
            }
            Event::End(TagEnd::Heading(level)) => {
                if let Some((start, title)) = heading.take() {
                    let mut name = anchor(&title);
                    let times = used.entry(name.clone()).or_default();
                    *times += 1;
                    if *times > 1 {
                        name = format!("{name}-{}", *times - 1);
                    }
                    if let Event::Start(Tag::Heading { id, .. }) = &mut events[start] {
                        *id = Some(name.clone().into());
                    }
                    contents.push((level, name, title));
                }
                events.push(event);
            }
            // Wide tables scroll on their own instead of widening the page.
            Event::Start(Tag::Table(_)) => events.extend([Event::Html("<div class=\"table\">".into()), event]),
            Event::End(TagEnd::Table) => events.extend([event, Event::Html("</div>".into())]),
            Event::Start(Tag::Link { link_type, dest_url, title, id }) => {
                events.push(Event::Start(Tag::Link { link_type, dest_url: link(dest_url), title, id }));
            }
            // Shown as written.
            Event::Html(text) | Event::InlineHtml(text) => events.push(Event::Text(text)),
            other => events.push(other),
        }
    }
    let mut body = String::new();
    html::push_html(&mut body, events.into_iter());
    (body, contents)
}

fn page(guide: &Guide) -> String {
    let (body, headings) = render(guide.markdown);
    let mut contents = String::new();
    for (level, name, title) in headings.iter().filter(|h| matches!(h.0, HeadingLevel::H2 | HeadingLevel::H3)) {
        let class = if *level == HeadingLevel::H3 { " class=\"sub\"" } else { "" };
        let _ = write!(contents, "<a{class} href=\"#{name}\">{}</a>", escape(title));
    }
    let mut guides = String::new();
    for other in &GUIDES {
        let current = if other.path == guide.path { " aria-current=\"page\"" } else { "" };
        let _ = write!(guides, "<a href=\"{}\"{current}>{}</a>", other.path, other.name);
    }
    include_str!("../../../../frontend/docs.html")
        .replace("<!--NAME-->", guide.name)
        .replace("<!--VERSION-->", env!("CARGO_PKG_VERSION"))
        .replace("<!--GUIDES-->", &guides)
        .replace("<!--CONTENTS-->", &contents)
        .replace("<!--BODY-->", &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_link_inside_the_docs_leads_somewhere() {
        let places: HashMap<&str, Vec<String>> = GUIDES
            .iter()
            .map(|g| (g.path, render(g.markdown).1.into_iter().map(|(_, name, _)| name).collect()))
            .collect();
        for guide in &GUIDES {
            let body = render(guide.markdown).0;
            for url in body.split("<a href=\"").skip(1).filter_map(|rest| rest.split('"').next()) {
                if url.starts_with("https://") || url.starts_with("http://") {
                    continue;
                }
                let (path, place) = url.split_once('#').map_or((url, None), |(path, place)| (path, Some(place)));
                let path = if path.is_empty() { guide.path } else { path };
                let found = places.get(path).is_some_and(|names| place.is_none_or(|p| names.iter().any(|n| n == p)));
                assert!(found, "{}: {url}", guide.file);
            }
        }
    }

    #[test]
    fn renders_markdown() {
        let (body, headings) = render("## The `x` & y\n\n## The x & y\n\n|a|\n|-|\n|b|\n\n<script>no</script>\n");
        assert_eq!(headings[0].1, "the-x--y");
        assert_eq!(headings[1].1, "the-x--y-1");
        assert!(body.contains("<h2 id=\"the-x--y\">"));
        assert!(body.contains("<div class=\"table\"><table>"));
        assert!(!body.contains("<script>"));
        for page in PAGES.iter() {
            assert!(!page.contains("<!--"), "a placeholder is left");
        }
    }
}
