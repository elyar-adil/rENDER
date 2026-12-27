//! Built-in new-tab page shown for home navigations.

use std::fmt::Write;

use render_net::Url;

use crate::settings::html_escape;

/// The title used by the browser chrome for the built-in home page.
pub const HOME_TITLE: &str = "新标签页";

/// Per-session summary of successful top-level HTTP(S) loads. Keep only
/// origins, never a full navigation URL, page title or arbitrary page content.
#[derive(Default)]
pub struct HomeActivity {
    recent: Vec<String>,
    visits: u64,
    https: u64,
}

impl HomeActivity {
    pub fn record(&mut self, url: &Url) {
        if !matches!(url.scheme(), "https" | "http") {
            return;
        }
        self.visits = self.visits.saturating_add(1);
        if url.scheme() == "https" {
            self.https = self.https.saturating_add(1);
        }
        let origin = url.origin().ascii_serialization();
        self.recent.retain(|old| old != &origin);
        self.recent.truncate(3);
        self.recent.insert(0, origin);
    }

    /// Render one immutable snapshot. Insert escaped links last, so a site
    /// name is never interpreted as a template marker.
    #[must_use]
    pub fn html(&self) -> String {
        if self.recent.is_empty() {
            return HOME_HTML.to_owned();
        }
        let mut links = String::from(r#"<div class="recent-links">"#);
        for origin in &self.recent {
            let escaped = html_escape(origin);
            let _ = write!(
                links,
                r#"<a href="{escaped}/" title="{escaped}">{escaped}</a>"#
            );
        }
        links.push_str("</div>");
        HOME_HTML
            .replacen("<!--visits-->0", &self.visits.to_string(), 1)
            .replacen("<!--https-->0", &self.https.to_string(), 1)
            .replacen(EMPTY_RECENT, &links, 1)
    }
}

const EMPTY_RECENT: &str = r#"<p class="empty">浏览网页后，这里会显示最近访问的 4 个网站。</p>"#;

/// A self-contained start page. The shell's address bar owns search, and
/// the shortcuts use ordinary HTTPS links with no third-party icon fetches.
pub const HOME_HTML: &str = r##"<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta name="color-scheme" content="light dark">
  <title>新标签页</title>
  <style>
    :root {
      color-scheme: light;
      --page: #f3f7fb;
      --surface: #ffffff;
      --ink: #182c45;
      --muted: #586e86;
      --line: #dfe8f1;
      --blue: #245eca;
      --green: #087873;
      --sky: #e3f2ff;
      --hover: #eaf3ff;
      --focus: #5794ec;
      font-family: system-ui, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif;
    }
    * { box-sizing: border-box; }
    html, body { margin: 0; min-height: 100%; background: var(--page); color: var(--ink); }
    main { width: calc(100% - 64px); max-width: 920px; margin: 0 auto; padding: 7vh 0 36px; }
    h1, h2, p, ul { margin: 0; padding: 0; }
    h1 { font-size: 20px; line-height: 28px; margin: 28px 0 14px; }
    h2 { font-size: 17px; line-height: 24px; }
    p { font-size: 14px; line-height: 22px; color: var(--muted); }
    a { text-decoration: none; color: var(--ink); }
    a:focus-visible { outline: 2px solid var(--focus); outline-offset: 2px; }
    .sky { position: relative; overflow: hidden; border-radius: 22px; height: 150px; background: var(--sky); }
    .lake { position: absolute; right: 0; top: 0; }
    .identity { position: relative; padding: 36px 0 0 32px; }
    .wordmark { display: flex; align-items: center; gap: 12px; font-size: 32px; font-weight: 700; line-height: 44px; }
    .identity p { margin-top: 10px; color: #345876; }
    ul { display: grid; grid-template-columns: repeat(4, minmax(0, 1fr)); gap: 12px; list-style: none; }
    li { display: block; list-style: none; }
    .tile, .activity { border: 1px solid var(--line); border-radius: 15px; background: var(--surface); }
    .tile { height: 86px; display: flex; align-items: center; gap: 14px; padding: 0 18px; }
    .tile:hover { background: var(--hover); border-color: var(--focus); }
    .tile strong { display: block; font-size: 16px; line-height: 24px; }
    .tile small { display: block; font-size: 12px; line-height: 20px; color: var(--muted); }
    .details { margin-top: 26px; display: grid; grid-template-columns: minmax(0, 3fr) minmax(0, 2fr); gap: 14px; }
    .activity { padding: 20px 22px; }
    .section-title { display: flex; align-items: center; gap: 9px; }
    .empty { margin-top: 22px; }
    .recent-links { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 8px 16px; margin-top: 14px; }
    .recent-links a { display: block; overflow: hidden; color: var(--blue); font-size: 14px; line-height: 24px; white-space: nowrap; text-overflow: ellipsis; }
    .recent-links a:hover { text-decoration: underline; }
    .metrics { display: flex; align-items: center; gap: 28px; margin-top: 13px; }
    .metrics strong { display: block; color: var(--blue); font-size: 24px; line-height: 30px; }
    .metrics .https { color: var(--green); }
    .metrics p { font-size: 13px; line-height: 20px; }
    .scope { margin-top: 16px; font-size: 12px; text-align: center; }
    @media (max-width: 850px) {
      .tile { padding: 0 12px; gap: 9px; }
      .lake { right: -100px; }
    }
    @media (max-width: 740px) {
      main { width: calc(100% - 32px); padding-top: 20px; }
      ul { grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 10px; }
      .tile { height: 70px; }
      .details { grid-template-columns: minmax(0, 1fr); margin-top: 16px; }
      .identity { padding-left: 20px; }
      .lake { right: -128px; }
      h1 { margin-top: 20px; }
    }
    @media (max-width: 510px) {
      .lake { right: -90px; top: 76px; }
      .identity { padding-top: 18px; }
      .identity p { margin-top: 3px; font-size: 13px; }
      .sky { height: 220px; }
      .recent-links { grid-template-columns: minmax(0, 1fr); }
    }
    @media (max-width: 370px) {
      .tile { padding: 0 6px; gap: 6px; }
      .tile small { display: none; }
    }
    @media (prefers-color-scheme: dark) {
      :root {
        color-scheme: dark;
        --page: #101925;
        --surface: #1a2839;
        --line: #2a3c52;
        --ink: #eaf2fc;
        --muted: #aabdd2;
        --blue: #8bbaff;
        --green: #6cd7c1;
        --hover: #253c54;
        --sky: #173653;
        --focus: #84baff;
      }
      .identity p { color: #c0d8ef; }
      .lake { opacity: 0.72; }
    }
  </style>
</head>
<body>
  <main>
    <section id="favorites" aria-labelledby="favorites-title" data-start-page-primary="favorites">
      <div class="sky">
        <svg class="lake" width="600" height="150" viewBox="0 0 600 150" aria-hidden="true">
          <defs>
            <linearGradient id="ridge" x1="0" x2="1" y1="0" y2="0">
              <stop offset="0" stop-color="#8adadd" stop-opacity="0"/>
              <stop offset=".52" stop-color="#83ccdc"/>
              <stop offset="1" stop-color="#599add"/>
            </linearGradient>
            <linearGradient id="water" x1="0" x2="1" y1="0" y2=".8">
              <stop offset="0" stop-color="#93e2e5" stop-opacity="0"/>
              <stop offset=".48" stop-color="#83e1de"/>
              <stop offset="1" stop-color="#3db5d0"/>
            </linearGradient>
          </defs>
          <circle cx="405" cy="58" r="38" fill="#ffd09a"/>
          <path d="M176 95L289 32L350 69L388 53L431 80L522 18L600 65V114L176 103Z" fill="#b3d9f6"/>
          <path d="M6 150Q89 129 162 93L241 52L340 93L376 85L424 99L539 49L600 76V150H6Z" fill="url(#ridge)"/>
          <path d="M155 117Q310 95 361 105Q431 91 489 70L600 32V120L155 117Z" fill="#4189b9"/>
          <path d="M0 150Q164 108 344 111H600V150Z" fill="url(#water)"/>
          <path d="M302 150L486 123Q522 117 558 89L600 72V150Z" fill="#157c97"/>
          <path d="M460 150L600 104V150Z" fill="#166385"/>
          <path d="M277 119H378M338 124H408M235 135H333M390 117H423" fill="none" stroke="#e0fafb" stroke-width="2"/>
          <path d="M388 111L391 113H409L413 111Z" fill="#245979"/>
          <path d="M400 83L386 109H400ZM402 89L411 109H402Z" fill="#fff"/>
          <path d="M322 36q7-1 12 5q4-8 12-9M351 21q6 0 9 4q3-6 9-7" stroke="#4b83af" stroke-width="2" fill="none"/>
        </svg>
        <div class="identity">
          <div class="wordmark">
            <svg width="42" height="42" viewBox="0 0 42 42" aria-hidden="true">
              <path d="M12 0H30Q42 0 42 12V30Q42 42 30 42H12Q0 42 0 30V12Q0 0 12 0Z" fill="#f7faff"/>
              <path d="M4 37L26 17L12 18Q36 0 41 11V22Q37 33 6 39Z" fill="#225de4"/>
              <path d="M1 7Q7 14 23 21L17 28Q4 25 1 19Z" fill="#06afdb"/>
            </svg>
            <span>rENDER</span>
          </div>
          <p>在地址栏输入网址或搜索关键词</p>
        </div>
      </div>
      <h1 id="favorites-title">常用网站</h1>
      <nav aria-label="常用网站">
        <ul>
          <li><a class="tile" href="https://www.baidu.com/">
            <svg width="42" height="42" viewBox="0 0 42 42" aria-hidden="true" fill="#fff">
              <path d="M12 0H30Q42 0 42 12V30Q42 42 30 42H12Q0 42 0 30V12Q0 0 12 0Z" fill="#3359ee"/>
              <ellipse cx="10" cy="17" rx="3" ry="4"/><ellipse cx="17" cy="11" rx="3" ry="4"/><ellipse cx="25" cy="11" rx="3" ry="4"/><ellipse cx="32" cy="17" rx="3" ry="4"/><path d="M21 17Q24 17 29 24C36 34 26 35 21 32C16 35 6 34 13 24Q18 17 21 17Z"/>
            </svg>
            <span><strong>百度</strong><small>baidu.com</small></span>
          </a></li>
          <li><a class="tile" href="https://www.hao123.com/">
            <svg width="42" height="42" viewBox="0 0 42 42" aria-hidden="true" fill="#fff">
              <path d="M12 0H30Q42 0 42 12V30Q42 42 30 42H12Q0 42 0 30V12Q0 0 12 0Z" fill="#159970"/>
              <path d="M7 20L21 8L35 20V22H32V33H24V24H18V33H10V22H7Z"/>
            </svg>
            <span><strong>hao123</strong><small>hao123.com</small></span>
          </a></li>
          <li><a class="tile" href="https://www.bilibili.com/">
            <svg width="42" height="42" viewBox="0 0 42 42" aria-hidden="true" fill="#fff">
              <path d="M12 0H30Q42 0 42 12V30Q42 42 30 42H12Q0 42 0 30V12Q0 0 12 0Z" fill="#ed6795"/>
              <g stroke="#fff" stroke-width="3" fill="none"><rect x="8" y="13" width="26" height="19" rx="5"/><path d="M13 7L19 13M29 7L23 13M15 19V25M27 19V25"/></g>
            </svg>
            <span><strong>哔哩哔哩</strong><small>bilibili.com</small></span>
          </a></li>
          <li><a class="tile" href="https://www.zhihu.com/">
            <svg width="42" height="42" viewBox="0 0 42 42" aria-hidden="true" fill="#fff">
              <path d="M12 0H30Q42 0 42 12V30Q42 42 30 42H12Q0 42 0 30V12Q0 0 12 0Z" fill="#197aed"/>
              <path d="M12 8L8 16M11 12H22M16 12L15 24L9 33M8 21H22M16 23L21 31M25 12H33V28H30L27 31V28H25Z" stroke="#fff" stroke-width="2.6" fill="none"/>
            </svg>
            <span><strong>知乎</strong><small>zhihu.com</small></span>
          </a></li>
          <li><a class="tile" href="https://weibo.com/">
            <svg width="42" height="42" viewBox="0 0 42 42" aria-hidden="true" fill="#fff">
              <path d="M12 0H30Q42 0 42 12V30Q42 42 30 42H12Q0 42 0 30V12Q0 0 12 0Z" fill="#e74a47"/>
              <path d="M7 26Q6 21 13 15Q20 9 19 17Q29 13 27 20Q38 24 27 31Q9 37 7 26Z"/><ellipse cx="19" cy="25" rx="6" ry="5" fill="#e74a47"/><circle cx="17" cy="24" r="2"/><path d="M25 8Q35 7 35 18M25 13Q30 12 30 18" stroke="#fff" stroke-width="2.5" fill="none"/>
            </svg>
            <span><strong>微博</strong><small>weibo.com</small></span>
          </a></li>
          <li><a class="tile" href="https://www.taobao.com/">
            <svg width="42" height="42" viewBox="0 0 42 42" aria-hidden="true" fill="#fff">
              <path d="M12 0H30Q42 0 42 12V30Q42 42 30 42H12Q0 42 0 30V12Q0 0 12 0Z" fill="#f8782c"/>
              <path d="M11 15H31L33 33H9Z"/><path d="M16 18V13A5 5 0 0 1 26 13V18" stroke="#fff" stroke-width="2.6" fill="none"/><path d="M16 22Q21 30 26 22" stroke="#f8782c" stroke-width="2.6" fill="none"/>
            </svg>
            <span><strong>淘宝</strong><small>taobao.com</small></span>
          </a></li>
          <li><a class="tile" href="https://www.jd.com/">
            <svg width="42" height="42" viewBox="0 0 42 42" aria-hidden="true" fill="#fff">
              <path d="M12 0H30Q42 0 42 12V30Q42 42 30 42H12Q0 42 0 30V12Q0 0 12 0Z" fill="#e33540"/>
              <path d="M21 8L34 14L21 20L8 14ZM8 17L20 23V35L8 29ZM34 17L22 23V35L34 29Z"/>
            </svg>
            <span><strong>京东</strong><small>jd.com</small></span>
          </a></li>
          <li><a class="tile" href="https://www.163.com/">
            <svg width="42" height="42" viewBox="0 0 42 42" aria-hidden="true" fill="#fff">
              <path d="M12 0H30Q42 0 42 12V30Q42 42 30 42H12Q0 42 0 30V12Q0 0 12 0Z" fill="#ce2d36"/>
              <path d="M12 9H33V31Q33 34 30 34H10Q6 34 6 29V17H9V29Q9 31 12 31Z"/><path d="M16 14H29V20H16Z" fill="#ce2d36"/><path d="M16 24H29M16 28H26" stroke="#ce2d36" stroke-width="2"/>
            </svg>
            <span><strong>网易</strong><small>163.com</small></span>
          </a></li>
        </ul>
      </nav>
    </section>
    <div class="details">
      <section class="activity" aria-labelledby="recent-title" data-dynamic-section="recently-visited">
        <div class="section-title">
          <svg width="21" height="21" viewBox="0 0 21 21" fill="none" stroke="#4987de" stroke-width="2" aria-hidden="true">
            <path d="M3 9A8 8 0 1 1 4 15M2 4V9H7M11 6V11L15 13"/>
          </svg>
          <h2 id="recent-title">最近访问</h2>
        </div>
        <p class="empty">浏览网页后，这里会显示最近访问的 4 个网站。</p>
      </section>
      <section class="activity" aria-labelledby="privacy-title" data-dynamic-section="privacy-report">
        <div class="section-title">
          <svg width="21" height="21" viewBox="0 0 21 21" fill="none" stroke="#19a596" stroke-width="2" aria-hidden="true">
            <path d="M11 2L19 5Q19 16 11 19Q3 16 3 5ZM7 10L10 13L15 8"/>
          </svg>
          <h2 id="privacy-title">隐私报告</h2>
        </div>
        <div class="metrics">
          <p><strong><!--visits-->0</strong>网页访问次数</p>
          <p><strong class="https"><!--https-->0</strong>HTTPS 访问次数</p>
        </div>
      </section>
    </div>
    <p class="scope">最近访问和隐私报告仅统计本次会话，退出浏览器后清空。</p>
  </main>
</body>
</html>"##;

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use render_core::document::Document;
    use render_core::dom::{Dom, ElementData, NodeId, NodeKind};

    use super::{EMPTY_RECENT, HOME_HTML, HOME_TITLE, HomeActivity, Url};

    #[test]
    fn activity_keeps_four_unique_origins_and_counts_all_successful_web_visits() {
        let mut activity = HomeActivity::default();
        for address in ["file:///tmp/private", "data:,private", "render://settings"] {
            activity.record(&Url::parse(address).unwrap());
        }
        assert_eq!(activity.html(), HOME_HTML);
        for address in [
            "https://old.test/",
            "http://site.test/",
            "https://site.test/",
            "http://[::1]:8000/",
            "https://site.test:8443/",
            "https://guest:private@SITE.test:443/private?key=secret#fragment",
        ] {
            activity.record(&Url::parse(address).unwrap());
        }
        assert_eq!(
            activity.recent,
            [
                "https://site.test",
                "https://site.test:8443",
                "http://[::1]:8000",
                "http://site.test",
            ]
        );
        let html = activity.html();
        assert!(!html.contains(EMPTY_RECENT));
        assert!(!html.contains("private"));
        assert!(!html.contains("secret"));
        assert!(!html.contains("fragment"));
        assert!(html.contains("<strong>6</strong>网页访问次数"));
        assert!(html.contains(r#"<strong class="https">4</strong>HTTPS 访问次数"#));
        let document = Document::parse(&html);
        assert!(document.html_errors().is_empty());
        let links = elements_named(document.dom(), "a")
            .filter_map(|(_, link)| attribute(link, "href"))
            .skip(8)
            .collect::<Vec<_>>();
        assert_eq!(
            links,
            [
                "https://site.test/",
                "https://site.test:8443/",
                "http://[::1]:8000/",
                "http://site.test/",
            ]
        );
    }

    #[test]
    fn activity_escapes_origin_text_and_quoted_link_attributes() {
        let mut activity = HomeActivity::default();
        activity.record(&Url::parse("https://a&b.test/").unwrap());
        assert!(activity.html().contains(
            r#"<a href="https://a&amp;b.test/" title="https://a&amp;b.test">https://a&amp;b.test</a>"#
        ));
    }

    fn elements(dom: &Dom) -> impl Iterator<Item = (NodeId, &ElementData)> {
        let mut stack = vec![dom.document()];
        let mut matches = Vec::new();

        while let Some(node_id) = stack.pop() {
            let Some(node) = dom.node(node_id) else {
                continue;
            };
            if let NodeKind::Element(element) = node.kind() {
                matches.push((node_id, element));
            }
            stack.extend(node.children().iter().rev().copied());
        }

        matches.into_iter()
    }

    fn elements_named<'a>(
        dom: &'a Dom,
        name: &'a str,
    ) -> impl Iterator<Item = (NodeId, &'a ElementData)> {
        elements(dom).filter(move |(_, element)| element.local_name == name)
    }

    fn attribute<'a>(element: &'a ElementData, name: &str) -> Option<&'a str> {
        element
            .attributes
            .iter()
            .find(|attribute| attribute.local_name == name)
            .map(|attribute| attribute.value.as_str())
    }

    #[test]
    fn home_document_parses_in_standards_mode_without_errors() {
        let document = Document::parse(HOME_HTML);

        assert!(
            document.html_errors().is_empty(),
            "{:?}",
            document.html_errors()
        );
        assert_eq!(document.quirks_mode().as_str(), "no-quirks");
        assert_eq!(elements_named(document.dom(), "title").count(), 1);
        assert_eq!(HOME_TITLE, "新标签页");
    }

    #[test]
    fn address_bar_remains_the_only_search_surface() {
        let document = Document::parse(HOME_HTML);
        let dom = document.dom();

        assert_eq!(elements_named(dom, "form").count(), 0);
        assert_eq!(
            elements_named(dom, "input")
                .filter(|(_, input)| attribute(input, "type") == Some("search"))
                .count(),
            0
        );
        assert!(elements(dom).all(|(_, element)| attribute(element, "role") != Some("search")));
    }

    #[test]
    fn favorite_links_are_unique_https_destinations() {
        let document = Document::parse(HOME_HTML);
        let hrefs = elements_named(document.dom(), "a")
            .map(|(_, link)| attribute(link, "href").expect("every favorite has an href"))
            .collect::<Vec<_>>();

        assert!(hrefs.len() >= 8, "expected a useful set of favorites");
        assert!(hrefs.iter().all(|href| href.starts_with("https://")));
        assert_eq!(
            hrefs.iter().copied().collect::<HashSet<_>>().len(),
            hrefs.len()
        );
        assert!(hrefs.contains(&"https://www.hao123.com/"));
    }

    #[test]
    fn favorites_are_the_primary_start_page_content() {
        let document = Document::parse(HOME_HTML);
        let dom = document.dom();
        let main = elements_named(dom, "main")
            .next()
            .expect("one main landmark");
        let first_element_child = dom
            .node(main.0)
            .expect("main node")
            .children()
            .iter()
            .filter_map(|child| dom.node(*child))
            .find_map(|node| match node.kind() {
                NodeKind::Element(element) => Some(element),
                _ => None,
            })
            .expect("main has element content");

        assert_eq!(first_element_child.local_name, "section");
        assert_eq!(attribute(first_element_child, "id"), Some("favorites"));
        assert_eq!(
            attribute(first_element_child, "data-start-page-primary"),
            Some("favorites")
        );
        assert_eq!(elements_named(dom, "nav").count(), 1);
        assert_eq!(elements_named(dom, "h1").count(), 1);
    }

    #[test]
    fn home_does_not_regress_into_a_marketing_landing_page() {
        let document = Document::parse(HOME_HTML);
        let dom = document.dom();

        assert_eq!(elements_named(dom, "header").count(), 0);
        assert_eq!(elements_named(dom, "footer").count(), 0);
        assert_eq!(elements_named(dom, "script").count(), 0);
        assert_eq!(elements_named(dom, "img").count(), 0);
        assert!(!HOME_HTML.contains("class=\"hero\""));
        assert!(!HOME_HTML.contains("class=\"brand\""));
        assert!(!HOME_HTML.contains("宣传"));
        assert!(!HOME_HTML.contains("天气"));
        assert!(!HOME_HTML.contains("新闻"));
    }

    #[test]
    fn dynamic_sections_are_explicit_empty_states() {
        let document = Document::parse(HOME_HTML);
        let sections = elements_named(document.dom(), "section")
            .filter_map(|(_, section)| attribute(section, "data-dynamic-section"))
            .collect::<HashSet<_>>();

        assert_eq!(
            sections,
            HashSet::from(["recently-visited", "privacy-report"])
        );
    }
}
