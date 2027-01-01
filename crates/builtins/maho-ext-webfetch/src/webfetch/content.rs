use regex::Regex;
use std::sync::LazyLock;
static WHITESPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\t\x0c\x0b \u{00a0}]+").expect("literal pattern"));
static BEFORE_NEWLINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]+\n").expect("literal pattern"));
static AFTER_NEWLINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n[ \t]+").expect("literal pattern"));
static NEWLINES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").expect("literal pattern"));
pub fn reader_inner_text(node: &dom_query::NodeRef<'_>, normalize_spaces: bool) -> String {
    let text = node.text();
    let text = text.trim_matches(js_whitespace);
    if !normalize_spaces {
        return text.into();
    }
    let mut output = String::new();
    let mut whitespace = String::new();
    for character in text.chars() {
        if js_whitespace(character) {
            whitespace.push(character);
        } else {
            if whitespace.chars().count() >= 2 {
                output.push(' ');
            } else {
                output.push_str(&whitespace);
            }
            whitespace.clear();
            output.push(character);
        }
    }
    output.push_str(&whitespace);
    output
}
pub fn reader_link_density(node: &dom_query::NodeRef<'_>) -> f64 {
    let length = reader_inner_text(node, true).encode_utf16().count();
    if length == 0 {
        return 0.;
    }
    let links = dom_query::Selection::from(*node).select("a");
    let mut linked = 0.;
    for link in links.nodes() {
        let coefficient = if link
            .attr("href")
            .is_some_and(|href| href.starts_with('#') && href.len() > 1)
        {
            0.3
        } else {
            1.
        };
        linked += reader_inner_text(link, true).encode_utf16().count() as f64 * coefficient;
    }
    linked / length as f64
}
pub fn reader_text_density(node: &dom_query::NodeRef<'_>, tags: &[&str]) -> f64 {
    fn descendants_length(node: &dom_query::NodeRef<'_>, tags: &[&str]) -> usize {
        node.element_children()
            .iter()
            .map(|child| {
                let length = if child
                    .node_name()
                    .is_some_and(|name| tags.contains(&name.as_ref()))
                {
                    reader_inner_text(child, true).encode_utf16().count()
                } else {
                    0
                };
                length + descendants_length(child, tags)
            })
            .sum()
    }
    let length = reader_inner_text(node, true).encode_utf16().count();
    if length == 0 {
        return 0.;
    }
    descendants_length(node, tags) as f64 / length as f64
}
pub fn reader_initial_score(node: &dom_query::NodeRef<'_>, weight_classes: bool) -> i32 {
    static POSITIVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("(?i)article|body|content|entry|hentry|h-entry|main|page|pagination|post|text|blog|story").expect("literal pattern")
    });
    static NEGATIVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("(?i)-ad-|hidden|^hid$| hid$| hid |^hid |banner|combx|comment|com-|contact|footer|gdpr|masthead|media|meta|outbrain|promo|related|scroll|share|shoutbox|sidebar|skyscraper|sponsor|shopping|tags|widget").expect("literal pattern")
    });
    let name = node.node_name();
    let mut score = match name.as_deref() {
        Some("div") => 5,
        Some("pre" | "td" | "blockquote") => 3,
        Some("address" | "ol" | "ul" | "dl" | "dd" | "dt" | "li" | "form") => -3,
        Some("h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "th") => -5,
        _ => 0,
    };
    if weight_classes {
        for attribute in ["class", "id"] {
            if let Some(value) = node.attr(attribute) {
                if NEGATIVE.is_match(&value) {
                    score -= 25;
                }
                if POSITIVE.is_match(&value) {
                    score += 25;
                }
            }
        }
    }
    score
}
pub fn reader_has_single_tag(node: &dom_query::NodeRef<'_>, tag: &str) -> bool {
    let children = node.element_children();
    children.len() == 1
        && children[0].node_name().as_deref() == Some(tag)
        && !node.children().iter().any(|child| {
            child.is_text()
                && child
                    .text()
                    .chars()
                    .last()
                    .is_some_and(|character| !js_whitespace(character))
        })
}
pub fn reader_element_without_content(node: &dom_query::NodeRef<'_>) -> bool {
    let children = node.element_children();
    node.is_element()
        && node.text().trim_matches(js_whitespace).is_empty()
        && (children.is_empty()
            || children.len()
                == dom_query::Selection::from(*node)
                    .select("br, hr")
                    .nodes()
                    .len())
}
pub fn reader_has_child_block(node: &dom_query::NodeRef<'_>) -> bool {
    node.children().iter().any(|child| {
        child.node_name().is_some_and(|name| {
            matches!(
                name.as_ref(),
                "blockquote" | "dl" | "div" | "img" | "ol" | "p" | "pre" | "table" | "ul"
            )
        }) || reader_has_child_block(child)
    })
}
pub fn reader_is_phrasing(node: &dom_query::NodeRef<'_>) -> bool {
    if node.is_text() {
        return true;
    }
    let name = node.node_name();
    let name = name.as_deref().unwrap_or("");
    matches!(
        name,
        "abbr"
            | "audio"
            | "b"
            | "bdo"
            | "br"
            | "button"
            | "cite"
            | "code"
            | "data"
            | "datalist"
            | "dfn"
            | "em"
            | "embed"
            | "i"
            | "img"
            | "input"
            | "kbd"
            | "label"
            | "mark"
            | "math"
            | "meter"
            | "noscript"
            | "object"
            | "output"
            | "progress"
            | "q"
            | "ruby"
            | "samp"
            | "script"
            | "select"
            | "small"
            | "span"
            | "strong"
            | "sub"
            | "sup"
            | "textarea"
            | "time"
            | "var"
            | "wbr"
    ) || (matches!(name, "a" | "del" | "ins") && node.children().iter().all(reader_is_phrasing))
}
pub fn reader_is_whitespace(node: &dom_query::NodeRef<'_>) -> bool {
    (node.is_text() && node.text().trim_matches(js_whitespace).is_empty())
        || node.node_name().as_deref() == Some("br")
}
pub fn reader_prepare_div<'a>(node: dom_query::NodeRef<'a>) -> dom_query::NodeRef<'a> {
    let mut paragraph: Option<dom_query::NodeRef<'a>> = None;
    for child in node.children() {
        if reader_is_phrasing(&child) {
            if let Some(paragraph) = paragraph {
                paragraph.append_child(&child);
            } else if !reader_is_whitespace(&child) {
                child.before_html("<p></p>");
                let created = child.prev_sibling().expect("inserted paragraph");
                created.append_child(&child);
                paragraph = Some(created);
            }
        } else if let Some(current) = paragraph {
            while let Some(last) = current
                .children()
                .last()
                .copied()
                .filter(reader_is_whitespace)
            {
                last.remove_from_parent();
            }
            paragraph = None;
        }
    }
    if reader_has_single_tag(&node, "p") && reader_link_density(&node) < 0.25 {
        let paragraph = node.element_children()[0];
        node.replace_with(&paragraph);
        paragraph
    } else if !reader_has_child_block(&node) {
        node.rename("p");
        node
    } else {
        node
    }
}
pub fn reader_replace_breaks(root: &dom_query::NodeRef<'_>) {
    fn next_nonspace(mut node: Option<dom_query::NodeRef<'_>>) -> Option<dom_query::NodeRef<'_>> {
        while let Some(current) = node {
            if current.is_element() || !current.text().chars().all(js_whitespace) {
                break;
            }
            node = current.next_sibling();
        }
        node
    }
    let selection = dom_query::Selection::from(*root).select("br");
    for br in selection.nodes() {
        if br.parent().is_none() {
            continue;
        }
        let mut next = br.next_sibling();
        let mut replaced = false;
        while let Some(current) =
            next_nonspace(next).filter(|node| node.node_name().as_deref() == Some("br"))
        {
            replaced = true;
            next = current.next_sibling();
            current.remove_from_parent();
        }
        if !replaced {
            continue;
        }
        br.rename("p");
        br.remove_all_attrs();
        next = br.next_sibling();
        while let Some(current) = next {
            if current.node_name().as_deref() == Some("br")
                && next_nonspace(current.next_sibling())
                    .is_some_and(|node| node.node_name().as_deref() == Some("br"))
            {
                break;
            }
            if !reader_is_phrasing(&current) {
                break;
            }
            next = current.next_sibling();
            br.append_child(&current);
        }
        while let Some(last) = br.children().last().copied().filter(reader_is_whitespace) {
            last.remove_from_parent();
        }
        if let Some(parent) = br
            .parent()
            .filter(|parent| parent.node_name().as_deref() == Some("p"))
        {
            parent.rename("div");
        }
    }
}
pub fn reader_prepare_document(document: &dom_query::Document) {
    document.select("style").remove();
    if let Some(body) = document.select("body").nodes().first() {
        reader_replace_breaks(body);
    }
    for node in document.select("font").nodes() {
        node.rename("span");
    }
}
pub fn reader_next_node(
    mut node: dom_query::NodeRef<'_>,
    ignore_children: bool,
) -> Option<dom_query::NodeRef<'_>> {
    if !ignore_children && let Some(child) = node.first_element_child() {
        return Some(child);
    }
    loop {
        if let Some(sibling) = node.next_element_sibling() {
            return Some(sibling);
        }
        node = node.parent()?;
    }
}
pub fn reader_text_similarity(title: &str, heading: &str) -> f64 {
    let tokens = |text: &str| {
        text.to_lowercase()
            .split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let title = tokens(title);
    let heading = tokens(heading);
    if title.is_empty() || heading.is_empty() {
        return 0.;
    }
    let unique: Vec<_> = heading
        .iter()
        .filter(|token| !title.contains(token))
        .cloned()
        .collect();
    1. - unique.join(" ").len() as f64 / heading.join(" ").len() as f64
}
pub fn reader_header_duplicates_title(node: &dom_query::NodeRef<'_>, title: &str) -> bool {
    matches!(node.node_name().as_deref(), Some("h1" | "h2"))
        && reader_text_similarity(title, &reader_inner_text(node, false)) > 0.75
}
pub fn reader_valid_byline(node: &dom_query::NodeRef<'_>, match_string: &str) -> bool {
    static BYLINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("(?i)byline|author|dateline|writtenby|p-author").expect("literal pattern")
    });
    let length = node
        .text()
        .trim_matches(js_whitespace)
        .encode_utf16()
        .count();
    (node.attr("rel").as_deref() == Some("author")
        || node
            .attr("itemprop")
            .is_some_and(|value| value.contains("author"))
        || BYLINE.is_match(match_string))
        && length > 0
        && length < 100
}
pub fn reader_unlikely_candidate(node: &dom_query::NodeRef<'_>, match_string: &str) -> bool {
    static UNLIKELY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("(?i)-ad-|ai2html|banner|breadcrumbs|combx|comment|community|cover-wrap|disqus|extra|footer|gdpr|header|legends|menu|related|remark|replies|rss|shoutbox|sidebar|skyscraper|social|sponsor|supplemental|ad-break|agegate|pagination|pager|popup|yom-remote").expect("literal pattern")
    });
    static MAYBE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("(?i)and|article|body|column|content|main|shadow").expect("literal pattern")
    });
    let mut ancestor = node.parent();
    let mut protected = false;
    for _ in 0..4 {
        let Some(parent) = ancestor else {
            break;
        };
        if matches!(parent.node_name().as_deref(), Some("table" | "code")) {
            protected = true;
            break;
        }
        ancestor = parent.parent();
    }
    let class_unlikely = UNLIKELY.is_match(match_string)
        && !MAYBE.is_match(match_string)
        && !protected
        && !matches!(node.node_name().as_deref(), Some("body" | "a"));
    class_unlikely
        || node.attr("role").is_some_and(|role| {
            matches!(
                role.as_ref(),
                "menu"
                    | "menubar"
                    | "complementary"
                    | "navigation"
                    | "alert"
                    | "alertdialog"
                    | "dialog"
            )
        })
}
pub fn reader_probably_visible(node: &dom_query::NodeRef<'_>) -> bool {
    let style = node.attr("style").unwrap_or_default();
    let mut display = "";
    let mut visibility = "";
    for rule in style.split(';') {
        if let Some((key, value)) = rule.split_once(':') {
            let key = key.trim_matches(js_whitespace);
            let value = value.trim_matches(js_whitespace);
            if value.is_empty() {
                continue;
            }
            match key {
                "display" => display = value,
                "visibility" => visibility = value,
                _ => {}
            }
        }
    }
    display != "none"
        && visibility != "hidden"
        && !node.has_attr("hidden")
        && (node.attr("aria-hidden").as_deref() != Some("true")
            || node
                .attr("class")
                .is_some_and(|class| class.contains("fallback-image")))
}
pub fn reader_prepare_nodes<'a>(
    root: dom_query::NodeRef<'a>,
    title: &str,
    strip_unlikely: bool,
    metadata_byline: Option<&str>,
) -> (Vec<dom_query::NodeRef<'a>>, Option<String>) {
    let mut elements = Vec::new();
    let mut byline = None;
    let mut remove_title = true;
    let mut current = Some(root);
    while let Some(mut node) = current {
        let match_string = format!(
            "{} {}",
            node.attr("class").unwrap_or_default(),
            node.attr("id").unwrap_or_default()
        );
        let mut remove = !reader_probably_visible(&node)
            || (node.attr("aria-modal").as_deref() == Some("true")
                && node.attr("role").as_deref() == Some("dialog"));
        if !remove
            && byline.is_none()
            && metadata_byline.is_none_or(str::is_empty)
            && reader_valid_byline(&node, &match_string)
        {
            let end = reader_next_node(node, true);
            let mut descendant = reader_next_node(node, false);
            let mut author = node;
            while let Some(child) = descendant {
                if end.is_some_and(|marker| marker.id == child.id) {
                    break;
                }
                if child
                    .attr("itemprop")
                    .is_some_and(|value| value.contains("name"))
                {
                    author = child;
                    break;
                }
                descendant = reader_next_node(child, false);
            }
            byline = Some(author.text().trim_matches(js_whitespace).to_owned());
            remove = true;
        }
        if !remove && remove_title && reader_header_duplicates_title(&node, title) {
            remove_title = false;
            remove = true;
        }
        if !remove && strip_unlikely && reader_unlikely_candidate(&node, &match_string) {
            remove = true;
        }
        let tag = node.node_name();
        if !remove
            && matches!(
                tag.as_deref(),
                Some("div" | "section" | "header" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
            )
            && reader_element_without_content(&node)
        {
            remove = true;
        }
        if remove {
            current = reader_next_node(node, true);
            node.remove_from_parent();
            continue;
        }
        if matches!(
            tag.as_deref(),
            Some("section" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "td" | "pre")
        ) {
            elements.push(node);
        }
        if tag.as_deref() == Some("div") {
            node = reader_prepare_div(node);
            if node.node_name().as_deref() == Some("p") {
                elements.push(node);
            }
        }
        current = reader_next_node(node, false);
    }
    (elements, byline)
}
pub fn score_reader_candidates(
    elements: &[dom_query::NodeRef<'_>],
    weight_classes: bool,
) -> Vec<(dom_query::NodeId, f64)> {
    let mut candidates: Vec<(dom_query::NodeRef<'_>, f64)> = Vec::new();
    for element in elements {
        if element.parent().is_none_or(|parent| !parent.is_element()) {
            continue;
        }
        let text = reader_inner_text(element, true);
        let length = text.encode_utf16().count();
        if length < 25 {
            continue;
        }
        let commas = text
            .chars()
            .filter(|character| {
                matches!(
                    character,
                    ',' | '\u{060c}'
                        | '\u{fe50}'
                        | '\u{fe10}'
                        | '\u{fe11}'
                        | '\u{2e41}'
                        | '\u{2e34}'
                        | '\u{2e32}'
                        | '\u{ff0c}'
                )
            })
            .count();
        let content_score = 2. + commas as f64 + (length / 100).min(3) as f64;
        let mut ancestor = element.parent();
        for level in 0..5 {
            let Some(node) = ancestor else {
                break;
            };
            ancestor = node.parent();
            if !node.is_element() || node.parent().is_none_or(|parent| !parent.is_element()) {
                continue;
            }
            let index = if let Some(index) = candidates
                .iter()
                .position(|(candidate, _)| candidate.id == node.id)
            {
                index
            } else {
                candidates.push((node, f64::from(reader_initial_score(&node, weight_classes))));
                candidates.len() - 1
            };
            let divider = match level {
                0 => 1,
                1 => 2,
                _ => level * 3,
            };
            candidates[index].1 += content_score / divider as f64;
        }
    }
    for (node, score) in &mut candidates {
        *score *= 1. - reader_link_density(node);
    }
    candidates
        .into_iter()
        .map(|(node, score)| (node.id, score))
        .collect()
}
pub fn reader_top_candidates(
    candidates: &[(dom_query::NodeId, f64)],
) -> Vec<(dom_query::NodeId, f64)> {
    let mut top: Vec<(dom_query::NodeId, f64)> = Vec::new();
    for candidate in candidates {
        if let Some(index) = (0..5).find(|index| {
            top.get(*index)
                .is_none_or(|current| candidate.1 > current.1)
        }) {
            top.insert(index, *candidate);
            top.truncate(5);
        }
    }
    top
}
pub fn reader_refine_candidate<'a>(
    mut top: dom_query::NodeRef<'a>,
    ranked: &[(dom_query::NodeId, f64)],
    scores: &[(dom_query::NodeId, f64)],
    weight_classes: bool,
) -> dom_query::NodeRef<'a> {
    let score = |node: dom_query::NodeRef<'_>| {
        scores
            .iter()
            .find(|(id, _)| *id == node.id)
            .map(|(_, score)| *score)
    };
    let top_score =
        score(top).unwrap_or_else(|| f64::from(reader_initial_score(&top, weight_classes)));
    let alternatives: Vec<_> = ranked
        .iter()
        .skip(1)
        .filter(|(_, value)| *value / top_score >= 0.75)
        .map(|(id, _)| top.tree.get_unchecked(id))
        .collect();
    if alternatives.len() >= 3 {
        let mut ancestor = top.parent();
        while let Some(parent) = ancestor.filter(|node| node.node_name().as_deref() != Some("body"))
        {
            let containing = alternatives
                .iter()
                .filter(|alternative| {
                    let mut current = alternative.parent();
                    while let Some(node) = current {
                        if node.id == parent.id {
                            return true;
                        }
                        current = node.parent();
                    }
                    false
                })
                .count();
            if containing >= 3 {
                top = parent;
                break;
            }
            ancestor = parent.parent();
        }
    }
    let mut last =
        score(top).unwrap_or_else(|| f64::from(reader_initial_score(&top, weight_classes)));
    let threshold = last / 3.;
    let mut ancestor = top.parent();
    while let Some(parent) = ancestor.filter(|node| node.node_name().as_deref() != Some("body")) {
        if let Some(value) = score(parent) {
            if value < threshold {
                break;
            }
            if value > last {
                top = parent;
                break;
            }
            last = value;
        }
        ancestor = parent.parent();
    }
    while let Some(parent) = top.parent().filter(|parent| {
        parent.node_name().as_deref() != Some("body") && parent.element_children().len() == 1
    }) {
        top = parent;
    }
    top
}
pub fn reader_include_sibling(
    sibling: &dom_query::NodeRef<'_>,
    top: &dom_query::NodeRef<'_>,
    top_score: f64,
    sibling_score: Option<f64>,
) -> bool {
    if sibling.id == top.id {
        return true;
    }
    let class = top.attr("class").unwrap_or_default();
    let bonus = if !class.is_empty() && sibling.attr("class").unwrap_or_default() == class {
        top_score * 0.2
    } else {
        0.
    };
    if sibling_score.is_some_and(|score| score + bonus >= 10_f64.max(top_score * 0.2)) {
        return true;
    }
    if sibling.node_name().as_deref() != Some("p") {
        return false;
    }
    let text = reader_inner_text(sibling, true);
    let length = text.encode_utf16().count();
    let density = reader_link_density(sibling);
    (length > 80 && density < 0.25)
        || (length < 80
            && length > 0
            && density == 0.
            && (text.ends_with('.') || text.contains(". ")))
}
pub fn reader_gather_siblings<'a>(
    top: dom_query::NodeRef<'a>,
    top_score: f64,
    scores: &[(dom_query::NodeId, f64)],
) -> dom_query::NodeRef<'a> {
    let parent = top.parent().expect("candidate has parent");
    let siblings = parent.element_children();
    parent.append_html("<div></div>");
    let article = parent.children().last().copied().expect("inserted article");
    for sibling in siblings {
        let score = scores
            .iter()
            .find(|(id, _)| *id == sibling.id)
            .map(|(_, value)| *value);
        if reader_include_sibling(&sibling, &top, top_score, score) {
            if !matches!(
                sibling.node_name().as_deref(),
                Some("div" | "article" | "section" | "p" | "ol" | "ul")
            ) {
                sibling.rename("div");
            }
            article.append_child(&sibling);
        }
    }
    article.remove_from_parent();
    article
}
pub fn reader_clean_styles(node: &dom_query::NodeRef<'_>) {
    if node.node_name().as_deref() == Some("svg") {
        return;
    }
    for attribute in [
        "align",
        "background",
        "bgcolor",
        "border",
        "cellpadding",
        "cellspacing",
        "frame",
        "hspace",
        "rules",
        "style",
        "valign",
        "vspace",
    ] {
        node.remove_attr(attribute);
    }
    if matches!(
        node.node_name().as_deref(),
        Some("table" | "th" | "td" | "hr" | "pre")
    ) {
        node.remove_attr("width");
        node.remove_attr("height");
    }
    for child in node.element_children() {
        reader_clean_styles(&child);
    }
}
fn copy_reader_subtree<'a>(
    source: dom_query::NodeRef<'_>,
    target: &'a dom_query::Tree,
) -> dom_query::NodeRef<'a> {
    let data = source
        .tree
        .query_node(&source.id, |node| node.data.clone())
        .expect("existing source node");
    let id = target.create_node(data);
    let node = target.get_unchecked(&id);
    for child in source.children() {
        node.append_child(&copy_reader_subtree(child, target));
    }
    node
}
pub fn reader_grab_article<'a>(
    document: &'a dom_query::Document,
    title: &str,
    metadata_byline: Option<&str>,
) -> Option<dom_query::NodeRef<'a>> {
    let body = document.select("body").nodes().first().copied()?;
    let cache = document.tree.clone();
    let mut attempts = Vec::new();
    let mut byline = metadata_byline.map(str::to_owned);
    for (strip, weight, clean) in [
        (true, true, true),
        (false, true, true),
        (false, false, true),
        (false, false, false),
    ] {
        body.remove_children();
        for child in cache.get_unchecked(&body.id).children() {
            body.append_child(&copy_reader_subtree(child, &document.tree));
        }
        let root = document.select("html").nodes()[0];
        let (elements, found_byline) = reader_prepare_nodes(root, title, strip, byline.as_deref());
        if found_byline.is_some() {
            byline = found_byline;
        }
        let scores = score_reader_candidates(&elements, weight);
        let ranked = reader_top_candidates(&scores);
        let candidate = ranked.first().map(|(id, _)| root.tree.get_unchecked(id));
        let synthetic = candidate.is_none_or(|node| node.node_name().as_deref() == Some("body"));
        let top = if synthetic {
            let children = body.children();
            body.append_html("<div></div>");
            let container = body.children().last().copied().expect("inserted candidate");
            for child in children {
                container.append_child(&child);
            }
            container
        } else {
            reader_refine_candidate(
                candidate.expect("candidate present"),
                &ranked,
                &scores,
                weight,
            )
        };
        let score = scores.iter().find(|(id, _)| *id == top.id).map_or_else(
            || f64::from(reader_initial_score(&top, weight)),
            |(_, score)| *score,
        );
        let article = reader_gather_siblings(top, score, &scores);
        reader_prepare_article(&article, weight, clean);
        if synthetic {
            top.set_attr("id", "readability-page-1");
            top.set_attr("class", "page");
        } else {
            let children = article.children();
            article.append_html("<div id='readability-page-1' class='page'></div>");
            let page = article.children().last().copied().expect("inserted page");
            for child in children {
                page.append_child(&child);
            }
        }
        let length = reader_inner_text(&article, true).encode_utf16().count();
        if length >= 80 {
            return Some(article);
        }
        attempts.push((article, length));
    }
    attempts.sort_by_key(|(_, length)| std::cmp::Reverse(*length));
    attempts
        .into_iter()
        .find(|(_, length)| *length > 0)
        .map(|(article, _)| article)
}
pub fn reader_fix_relative_uris(root: &dom_query::NodeRef<'_>, base: &str, document_url: &str) {
    static SRCSET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(\S+)(\s+[\d.]+[xw])?(\s*(?:,|$))").expect("literal pattern")
    });
    let absolute = |value: &str| {
        if base == document_url && value.starts_with('#') {
            value.to_owned()
        } else {
            super::parse_web_document::resolve_web_url(value, base)
                .map_or_else(|| value.to_owned(), String::from)
        }
    };
    let selection = dom_query::Selection::from(*root);
    for link in selection.select("a").nodes() {
        let Some(href) = link.attr("href").filter(|href| !href.is_empty()) else {
            continue;
        };
        if href.starts_with("javascript:") {
            let children = link.children();
            if children.len() == 1 && children[0].is_text() {
                link.replace_with(&children[0]);
            } else {
                link.rename("span");
                link.remove_all_attrs();
            }
        } else {
            link.set_attr("href", &absolute(&href));
        }
    }
    for media in selection
        .select("img,picture,figure,video,audio,source")
        .nodes()
    {
        for attribute in ["src", "poster"] {
            if let Some(value) = media.attr(attribute).filter(|value| !value.is_empty()) {
                media.set_attr(attribute, &absolute(&value));
            }
        }
        if let Some(value) = media.attr("srcset").filter(|value| !value.is_empty()) {
            let normalized = SRCSET.replace_all(&value, |capture: &regex::Captures<'_>| {
                format!(
                    "{}{}{}",
                    absolute(&capture[1]),
                    capture.get(2).map_or("", |part| part.as_str()),
                    &capture[3]
                )
            });
            media.set_attr("srcset", &normalized);
        }
    }
}
pub fn reader_jsonld(document: &dom_query::Document) -> (Option<String>, Option<String>) {
    static ARTICLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^Article|AdvertiserContentArticle|NewsArticle|AnalysisNewsArticle|AskPublicNewsArticle|BackgroundNewsArticle|OpinionNewsArticle|ReportageNewsArticle|ReviewNewsArticle|Report|SatiricalArticle|ScholarlyArticle|MedicalScholarlyArticle|SocialMediaPosting|BlogPosting|LiveBlogPosting|DiscussionForumPosting|TechArticle|APIReference$").expect("literal pattern")
    });
    static CONTEXT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^https?://schema\.org/?$").expect("literal pattern"));
    static CDATA: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*<!\[CDATA\[|\]\]>\s*$").expect("literal pattern"));
    let article = |value: &serde_json::Value| {
        value
            .get("@type")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|kind| ARTICLE.is_match(kind))
    };
    for script in document.select("script").nodes() {
        if script.attr("type").as_deref() != Some("application/ld+json") {
            continue;
        }
        let text = script.text();
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&CDATA.replace_all(&text, ""))
        else {
            continue;
        };
        let mut selected = if let Some(array) = parsed.as_array() {
            let Some(value) = array.iter().find(|value| article(value)) else {
                continue;
            };
            value
        } else {
            &parsed
        };
        let context = selected.get("@context").and_then(|context| {
            context
                .as_str()
                .or_else(|| context.get("@vocab").and_then(serde_json::Value::as_str))
        });
        if !context.is_some_and(|context| CONTEXT.is_match(context)) {
            continue;
        }
        if selected
            .get("@type")
            .is_none_or(|kind| kind.is_null() || kind.as_str() == Some(""))
        {
            let Some(value) = selected
                .get("@graph")
                .and_then(serde_json::Value::as_array)
                .and_then(|graph| graph.iter().find(|value| article(value)))
            else {
                continue;
            };
            selected = value;
        }
        if !article(selected) {
            continue;
        }
        let name = selected.get("name").and_then(serde_json::Value::as_str);
        let headline = selected.get("headline").and_then(serde_json::Value::as_str);
        let title = match (name, headline) {
            (Some(name), Some(headline)) if name != headline => {
                let title = reader_article_title(document);
                Some(
                    if reader_text_similarity(headline, &title) > 0.75
                        && reader_text_similarity(name, &title) <= 0.75
                    {
                        headline
                    } else {
                        name
                    }
                    .to_owned(),
                )
            }
            (Some(name), _) => Some(name.trim_matches(js_whitespace).to_owned()),
            (_, Some(headline)) => Some(headline.trim_matches(js_whitespace).to_owned()),
            _ => None,
        };
        let author = selected.get("author");
        let byline = author
            .and_then(|author| author.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(|name| name.trim_matches(js_whitespace).to_owned())
            .or_else(|| {
                let authors = author?.as_array()?;
                authors.first()?.get("name")?.as_str()?;
                Some(
                    authors
                        .iter()
                        .filter_map(|author| author.get("name").and_then(serde_json::Value::as_str))
                        .map(|name| name.trim_matches(js_whitespace))
                        .collect::<Vec<_>>()
                        .join(", "),
                )
            });
        return (title, byline);
    }
    (None, None)
}
pub fn reader_unescape_entities(text: &str) -> String {
    static NAMED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"&(quot|amp|apos|lt|gt);").expect("literal pattern"));
    static NUMERIC: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)&#(?:x([0-9a-f]+)|([0-9]+));").expect("literal pattern"));
    let named = NAMED.replace_all(text, |capture: &regex::Captures<'_>| match &capture[1] {
        "quot" => "\"",
        "amp" => "&",
        "apos" => "'",
        "lt" => "<",
        _ => ">",
    });
    NUMERIC
        .replace_all(&named, |capture: &regex::Captures<'_>| {
            let value = if let Some(hex) = capture.get(1) {
                u32::from_str_radix(hex.as_str(), 16)
            } else {
                capture[2].parse()
            };
            value
                .ok()
                .filter(|value| *value != 0)
                .and_then(char::from_u32)
                .unwrap_or('\u{fffd}')
                .to_string()
        })
        .into_owned()
}
pub fn reader_metadata(
    document: &dom_query::Document,
    jsonld_title: Option<&str>,
    jsonld_byline: Option<&str>,
) -> (String, Option<String>) {
    static PROPERTY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\s*(article|dc|dcterm|og|twitter)\s*:\s*(author|creator|description|published_time|title|site_name)\s*").expect("literal pattern")
    });
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^\s*(?:(dc|dcterm|og|twitter|parsely|weibo:(article|webpage))\s*[-\.:]\s*)?(author|creator|pub-date|description|title|site_name)\s*$").expect("literal pattern")
    });
    let mut values = std::collections::HashMap::new();
    for node in document.select("meta").nodes() {
        let Some(content) = node.attr("content").filter(|content| !content.is_empty()) else {
            continue;
        };
        let property = node.attr("property").unwrap_or_default();
        let key = if let Some(found) = PROPERTY.find(&property) {
            found
                .as_str()
                .to_lowercase()
                .chars()
                .filter(|character| !js_whitespace(*character))
                .collect::<String>()
        } else {
            let name = node.attr("name").unwrap_or_default();
            if !NAME.is_match(&name) {
                continue;
            }
            name.to_lowercase()
                .chars()
                .filter(|character| !js_whitespace(*character))
                .map(|character| if character == '.' { ':' } else { character })
                .collect()
        };
        values.insert(key, content.trim_matches(js_whitespace).to_owned());
    }
    let first = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| values.get(*key).filter(|value| !value.is_empty()).cloned())
    };
    let title = jsonld_title
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            first(&[
                "dc:title",
                "dcterm:title",
                "og:title",
                "weibo:article:title",
                "weibo:webpage:title",
                "title",
                "twitter:title",
                "parsely-title",
            ])
        })
        .unwrap_or_else(|| reader_article_title(document));
    let byline = jsonld_byline
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| first(&["dc:creator", "dcterm:creator", "author", "parsely-author"]))
        .or_else(|| {
            values
                .get("article:author")
                .filter(|value| url::Url::parse(value).is_err())
                .cloned()
        });
    (
        reader_unescape_entities(&title),
        byline.map(|value| reader_unescape_entities(&value)),
    )
}
pub fn reader_unwrap_noscript_images(document: &dom_query::Document) {
    fn single_image(mut node: dom_query::NodeRef<'_>) -> bool {
        loop {
            if node.node_name().as_deref() == Some("img") {
                return true;
            }
            let children = node.element_children();
            if children.len() != 1 || !node.text().trim_matches(js_whitespace).is_empty() {
                return false;
            }
            node = children[0];
        }
    }
    static IMAGE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\.(jpg|jpeg|png|webp)").expect("literal pattern"));
    for image in document.select("img").nodes() {
        if !image.attrs().iter().any(|attr| {
            matches!(
                attr.name.local.as_ref(),
                "src" | "srcset" | "data-src" | "data-srcset"
            ) || IMAGE.is_match(&attr.value)
        }) {
            image.remove_from_parent();
        }
    }
    for noscript in document.select("noscript").nodes() {
        if !single_image(*noscript) {
            continue;
        }
        let Some(previous) = noscript
            .prev_element_sibling()
            .filter(|node| single_image(*node))
        else {
            continue;
        };
        let old = if previous.node_name().as_deref() == Some("img") {
            previous
        } else {
            dom_query::Selection::from(previous).select("img").nodes()[0]
        };
        noscript.before_html("<div></div>");
        let temporary = noscript.prev_sibling().expect("inserted container");
        for child in noscript.children() {
            temporary.append_child(&copy_reader_subtree(child, &document.tree));
        }
        let image = dom_query::Selection::from(temporary).select("img").nodes()[0];
        for attr in old.attrs() {
            let name = attr.name.local.as_ref();
            if attr.value.is_empty()
                || (!matches!(name, "src" | "srcset") && !IMAGE.is_match(&attr.value))
            {
                continue;
            }
            if image.attr(name).is_some_and(|value| value == attr.value) {
                continue;
            }
            let target = if image.has_attr(name) {
                format!("data-old-{name}")
            } else {
                name.to_owned()
            };
            image.set_attr(&target, &attr.value);
        }
        let replacement = temporary
            .first_element_child()
            .expect("single image subtree");
        previous.replace_with(&replacement);
        temporary.remove_from_parent();
    }
}
pub fn reader_prepare_article(
    root: &dom_query::NodeRef<'_>,
    weight_classes: bool,
    clean_conditionally: bool,
) {
    static VIDEO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)//(www\.)?((dailymotion|youtube|youtube-nocookie|player\.vimeo|v\.qq)\.com|(archive|upload\.wikimedia)\.org|player\.twitch\.tv)").expect("literal pattern")
    });
    static SHARE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(\b|_)(share|sharedaddy)(\b|_)").expect("literal pattern")
    });
    reader_clean_styles(root);
    let selection = dom_query::Selection::from(*root);
    let tables: Vec<_> = selection
        .select("table")
        .nodes()
        .iter()
        .filter(|table| reader_data_table(table))
        .map(|table| table.id)
        .collect();
    reader_fix_lazy_images(root);
    if clean_conditionally {
        for tag in ["form", "fieldset"] {
            reader_clean_conditionally(root, tag, &tables, weight_classes);
        }
    }
    for tag in ["object", "embed", "footer", "link", "aside"] {
        for node in selection.select(tag).nodes().iter().rev() {
            let video = matches!(tag, "object" | "embed")
                && (node.attrs().iter().any(|attr| VIDEO.is_match(&attr.value))
                    || (tag == "object" && VIDEO.is_match(&node.inner_html())));
            if !video {
                node.remove_from_parent();
            }
        }
    }
    for top in root.element_children() {
        let end = reader_next_node(top, true);
        let mut current = reader_next_node(top, false);
        while let Some(node) = current {
            if end.is_some_and(|marker| marker.id == node.id) {
                break;
            }
            let name = format!(
                "{} {}",
                node.attr("class").unwrap_or_default(),
                node.attr("id").unwrap_or_default()
            );
            if SHARE.is_match(&name) && node.text().encode_utf16().count() < 500 {
                current = reader_next_node(node, true);
                node.remove_from_parent();
            } else {
                current = reader_next_node(node, false);
            }
        }
    }
    for tag in ["iframe", "input", "textarea", "select", "button"] {
        for node in selection.select(tag).nodes().iter().rev() {
            if tag != "iframe" || !node.attrs().iter().any(|attr| VIDEO.is_match(&attr.value)) {
                node.remove_from_parent();
            }
        }
    }
    for node in selection.select("h1,h2").nodes().iter().rev() {
        if reader_initial_score(node, weight_classes) - reader_initial_score(node, false) < 0 {
            node.remove_from_parent();
        }
    }
    if clean_conditionally {
        for tag in ["table", "ul", "div"] {
            reader_clean_conditionally(root, tag, &tables, weight_classes);
        }
    }
    reader_finish_article(root);
}
pub fn reader_simplify_nested(root: dom_query::NodeRef<'_>) {
    let mut current = Some(root);
    while let Some(node) = current {
        if node.parent().is_some()
            && matches!(node.node_name().as_deref(), Some("div" | "section"))
            && !node
                .attr("id")
                .is_some_and(|id| id.starts_with("readability"))
        {
            if reader_element_without_content(&node) {
                current = reader_next_node(node, true);
                node.remove_from_parent();
                continue;
            }
            if reader_has_single_tag(&node, "div") || reader_has_single_tag(&node, "section") {
                let child = node.element_children()[0];
                for attribute in node.attrs() {
                    child.set_attr(attribute.name.local.as_ref(), &attribute.value);
                }
                node.replace_with(&child);
                current = Some(child);
                continue;
            }
        }
        current = reader_next_node(node, false);
    }
}
pub fn reader_fix_lazy_images(root: &dom_query::NodeRef<'_>) {
    static BASE64: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^data:\s*([^\s;,]+)\s*;\s*base64\s*,").expect("literal pattern")
    });
    static IMAGE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\.(jpg|jpeg|png|webp)").expect("literal pattern"));
    static SRCSET: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\.(jpg|jpeg|png|webp)\s+\d").expect("literal pattern"));
    static SRC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s*\S+\.(jpg|jpeg|png|webp)\S*\s*$").expect("literal pattern")
    });
    for node in dom_query::Selection::from(*root)
        .select("img,picture,figure")
        .nodes()
    {
        let src = node.attr("src").unwrap_or_default();
        if let Some(parts) = BASE64.captures(&src) {
            if parts
                .get(1)
                .is_some_and(|value| value.as_str() == "image/svg+xml")
            {
                continue;
            }
            if node.attrs().iter().any(|attribute| {
                attribute.name.local.as_ref() != "src" && IMAGE.is_match(&attribute.value)
            }) && src[parts.get(0).expect("full match").end()..]
                .encode_utf16()
                .count()
                < 133
            {
                node.remove_attr("src");
            }
        }
        if (node.attr("src").is_some_and(|value| !value.is_empty())
            || node
                .attr("srcset")
                .is_some_and(|value| !value.is_empty() && value.as_ref() != "null"))
            && !node
                .attr("class")
                .unwrap_or_default()
                .to_lowercase()
                .contains("lazy")
        {
            continue;
        }
        for attribute in node.attrs() {
            if matches!(attribute.name.local.as_ref(), "src" | "srcset" | "alt") {
                continue;
            }
            let target = if SRCSET.is_match(&attribute.value) {
                "srcset"
            } else if SRC.is_match(&attribute.value) {
                "src"
            } else {
                continue;
            };
            if matches!(node.node_name().as_deref(), Some("img" | "picture")) {
                node.set_attr(target, &attribute.value);
            } else if node.node_name().as_deref() == Some("figure")
                && dom_query::Selection::from(*node)
                    .select("img,picture")
                    .is_empty()
            {
                node.append_html("<img>");
                node.children()
                    .last()
                    .expect("inserted image")
                    .set_attr(target, &attribute.value);
            }
        }
    }
}
pub fn reader_clean_conditionally(
    root: &dom_query::NodeRef<'_>,
    tag: &str,
    data_tables: &[dom_query::NodeId],
    weight_classes: bool,
) {
    static VIDEO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)//(www\.)?((dailymotion|youtube|youtube-nocookie|player\.vimeo|v\.qq)\.com|(archive|upload\.wikimedia)\.org|player\.twitch\.tv)").expect("literal pattern")
    });
    static SUSPICIOUS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(ad(vertising|vertisement)?|pub(licité)?|werb(ung)?|广告|Реклама|Anuncio|(loading|正在加载|Загрузка|chargement|cargando)(…|\.\.\.)?)$").expect("literal pattern")
    });
    for node in dom_query::Selection::from(*root)
        .select(tag)
        .nodes()
        .iter()
        .rev()
    {
        let selection = dom_query::Selection::from(*node);
        let text = reader_inner_text(node, true);
        let length = text.encode_utf16().count() as f64;
        let list_length = selection
            .select("ul,ol")
            .nodes()
            .iter()
            .map(|list| reader_inner_text(list, true).encode_utf16().count())
            .sum::<usize>() as f64;
        let is_list = matches!(tag, "ul" | "ol") || list_length / length > 0.9;
        let mut protected = data_tables.contains(&node.id) && tag == "table";
        let mut figure = false;
        let mut ancestor = node.parent();
        let mut depth = 0;
        while let Some(parent) = ancestor {
            protected |= data_tables.contains(&parent.id)
                || (depth <= 3 && parent.node_name().as_deref() == Some("code"));
            figure |= depth <= 3 && parent.node_name().as_deref() == Some("figure");
            ancestor = parent.parent();
            depth += 1;
        }
        protected |= selection
            .select("table")
            .nodes()
            .iter()
            .any(|table| data_tables.contains(&table.id));
        if protected {
            continue;
        }
        let base = reader_initial_score(node, false);
        let weight = reader_initial_score(node, weight_classes) - base;
        if weight < 0 {
            node.remove_from_parent();
            continue;
        }
        if text.matches(',').count() >= 10 {
            continue;
        }
        let p = selection.select("p").length();
        let img = selection.select("img").length();
        let li = selection.select("li").length() as isize - 100;
        let input = selection.select("input").length();
        let embeds = selection.select("object,embed,iframe");
        if embeds.nodes().iter().any(|embed| {
            embed.attrs().iter().any(|attr| VIDEO.is_match(&attr.value))
                || (embed.node_name().as_deref() == Some("object")
                    && VIDEO.is_match(&embed.inner_html()))
        }) {
            continue;
        }
        if SUSPICIOUS.is_match(&text) {
            node.remove_from_parent();
            continue;
        }
        let density = reader_link_density(node);
        let heading_density = reader_text_density(node, &["h1", "h2", "h3", "h4", "h5", "h6"]);
        let text_density = reader_text_density(
            node,
            &[
                "span",
                "li",
                "td",
                "blockquote",
                "dl",
                "div",
                "img",
                "ol",
                "p",
                "pre",
                "table",
                "ul",
            ],
        );
        let remove = (!figure && img > 1 && (p as f64) / (img as f64) < 0.5)
            || (!is_list && li > p as isize)
            || input > p / 3
            || (!is_list
                && !figure
                && heading_density < 0.9
                && length < 25.
                && (img == 0 || img > 2)
                && density > 0.)
            || (!is_list && weight < 25 && density > 0.2)
            || (weight >= 25 && density > 0.5)
            || (embeds.length() == 1 && length < 75.)
            || embeds.length() > 1
            || (img == 0 && text_density == 0.);
        let image_list_exception = is_list
            && node
                .element_children()
                .iter()
                .all(|child| child.element_children().len() <= 1)
            && img == selection.select("li").length();
        if remove && !image_list_exception {
            node.remove_from_parent();
        }
    }
}
pub fn reader_data_table(table: &dom_query::NodeRef<'_>) -> bool {
    if table.attr("role").as_deref() == Some("presentation")
        || table.attr("datatable").as_deref() == Some("0")
    {
        return false;
    }
    if table.attr("summary").is_some_and(|value| !value.is_empty()) {
        return true;
    }
    let selection = dom_query::Selection::from(*table);
    if selection
        .select("caption")
        .nodes()
        .first()
        .is_some_and(|caption| !caption.children().is_empty())
        || !selection.select("col,colgroup,tfoot,thead,th").is_empty()
    {
        return true;
    }
    if !selection.select("table").is_empty() {
        return false;
    }
    let span = |value: Option<&str>| {
        let value = value.unwrap_or_default();
        let value = value.trim_start_matches(js_whitespace);
        let (sign, value) = if let Some(rest) = value.strip_prefix('-') {
            (-1., rest)
        } else {
            (1., value.strip_prefix('+').unwrap_or(value))
        };
        let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
        let parsed = digits.parse::<f64>().unwrap_or(0.) * sign;
        if parsed == 0. { 1. } else { parsed }
    };
    let mut rows = 0.;
    let mut columns = 0_f64;
    for row in selection.select("tr").nodes() {
        rows += span(row.attr("rowspan").as_deref());
        let width = dom_query::Selection::from(*row)
            .select("td")
            .nodes()
            .iter()
            .map(|cell| span(cell.attr("colspan").as_deref()))
            .sum::<f64>();
        columns = columns.max(width);
    }
    if columns == 1. || rows == 1. {
        return false;
    }
    rows >= 10. || columns > 4. || rows * columns > 10.
}
pub fn reader_finish_article(root: &dom_query::NodeRef<'_>) {
    let selection = dom_query::Selection::from(*root);
    for heading in selection.select("h1").nodes() {
        heading.rename("h2");
    }
    for paragraph in selection.select("p").nodes().iter().rev() {
        if dom_query::Selection::from(*paragraph)
            .select("img,embed,object,iframe")
            .is_empty()
            && reader_inner_text(paragraph, false).is_empty()
        {
            paragraph.remove_from_parent();
        }
    }
    for br in selection.select("br").nodes() {
        let mut next = br.next_sibling();
        while let Some(node) = next {
            if node.is_element() || !node.text().chars().all(js_whitespace) {
                break;
            }
            next = node.next_sibling();
        }
        if next.is_some_and(|node| node.node_name().as_deref() == Some("p")) {
            br.remove_from_parent();
        }
    }
    for table in selection.select("table").nodes() {
        let tbody = if reader_has_single_tag(table, "tbody") {
            table.element_children()[0]
        } else {
            *table
        };
        if reader_has_single_tag(&tbody, "tr") {
            let row = tbody.element_children()[0];
            if reader_has_single_tag(&row, "td") {
                let cell = row.element_children()[0];
                cell.rename(if cell.children().iter().all(reader_is_phrasing) {
                    "p"
                } else {
                    "div"
                });
                table.replace_with(&cell);
            }
        }
    }
}
pub fn reader_clean_classes(node: &dom_query::NodeRef<'_>, preserved: &[&str]) {
    let classes = node.attr("class").unwrap_or_default();
    let classes = classes
        .split(js_whitespace)
        .filter(|class| preserved.contains(class))
        .collect::<Vec<_>>()
        .join(" ");
    if classes.is_empty() {
        node.remove_attr("class");
    } else {
        node.set_attr("class", &classes);
    }
    for child in node.element_children() {
        reader_clean_classes(&child, preserved);
    }
}
pub fn reader_article_title(document: &dom_query::Document) -> String {
    static WORDS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\s\u{feff}]+").expect("literal pattern"));
    static SEPARATOR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r" [|\-\\/>»] ").expect("literal pattern"));
    static FIRST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[^|\-\\/>»]*[|\-\\/>»]").expect("literal pattern"));
    static NORMALIZE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\s\u{feff}]{2,}").expect("literal pattern"));
    let original = document
        .select_single("head title")
        .text()
        .trim_matches(js_whitespace)
        .to_owned();
    let mut title = original.clone();
    let mut hierarchical = false;
    let count = |text: &str| WORDS.split(text).count();
    if let Some(separator) = SEPARATOR.find_iter(&title).last() {
        hierarchical = SEPARATOR
            .find_iter(&title)
            .any(|part| part.as_str().contains(['\\', '/', '>', '»']));
        title = original[..separator.start()].into();
        if count(&title) < 3 {
            title = FIRST.replace(&original, "").into_owned();
        }
    } else if title.contains(": ") {
        let matched = document.select("h1,h2").nodes().iter().any(|heading| {
            heading.text().trim_matches(js_whitespace) == title.trim_matches(js_whitespace)
        });
        if !matched {
            title = original[original.rfind(':').expect("colon present") + 1..].into();
            if count(&title) < 3 {
                title = original[original.find(':').expect("colon present") + 1..].into();
            } else if count(&original[..original.find(':').expect("colon present")]) > 5 {
                title = original.clone();
            }
        }
    } else if !(15..=150).contains(&title.encode_utf16().count()) {
        let headings = document.select("h1");
        if headings.length() == 1 {
            title = reader_inner_text(&headings.nodes()[0], true);
        }
    }
    title = NORMALIZE
        .replace_all(title.trim_matches(js_whitespace), " ")
        .into_owned();
    let words = count(&title);
    let stripped = original
        .chars()
        .filter(|character| !matches!(character, '|' | '-' | '\\' | '/' | '>' | '»'))
        .collect::<String>();
    if words <= 4 && (!hierarchical || words as isize != count(&stripped) as isize - 1) {
        title = original;
    }
    title
}
fn markdown_block(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "audio"
            | "blockquote"
            | "body"
            | "canvas"
            | "center"
            | "dd"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "frameset"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hgroup"
            | "hr"
            | "html"
            | "isindex"
            | "li"
            | "main"
            | "menu"
            | "nav"
            | "noframes"
            | "noscript"
            | "ol"
            | "output"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "tr"
            | "ul"
    )
}
fn markdown_void(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "command"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "keygen"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}
fn markdown_meaningful(name: &str) -> bool {
    matches!(
        name,
        "a" | "table"
            | "thead"
            | "tbody"
            | "tfoot"
            | "th"
            | "td"
            | "iframe"
            | "script"
            | "audio"
            | "video"
    )
}
pub fn markdown_blank(node: &dom_query::NodeRef<'_>) -> bool {
    fn contains_meaningful(node: &dom_query::NodeRef<'_>) -> bool {
        node.children().iter().any(|child| {
            let name = child.node_name();
            let name = name.as_deref().unwrap_or("");
            markdown_void(name) || markdown_meaningful(name) || contains_meaningful(child)
        })
    }
    let name = node.node_name();
    let name = name.as_deref().unwrap_or("");
    !markdown_void(name)
        && !markdown_meaningful(name)
        && node.text().chars().all(js_whitespace)
        && !contains_meaningful(node)
}
pub fn markdown_flanking(node: &dom_query::NodeRef<'_>) -> (String, String) {
    if node.node_name().is_some_and(|name| markdown_block(&name)) {
        return (String::new(), String::new());
    }
    let text = node.text();
    let leading_len = text.len() - text.trim_start_matches(js_whitespace).len();
    let trailing_start = if leading_len == text.len() {
        text.len()
    } else {
        text.trim_end_matches(js_whitespace).len()
    };
    let mut leading = text[..leading_len].to_owned();
    let mut trailing = text[trailing_start..].to_owned();
    let flanked = |sibling: Option<dom_query::NodeRef<'_>>, left: bool| {
        sibling.is_some_and(|sibling| {
            let name = sibling.node_name();
            if !sibling.is_text()
                && (!sibling.is_element() || markdown_block(name.as_deref().unwrap_or("")))
            {
                return false;
            }
            if left {
                sibling.text().ends_with(' ')
            } else {
                sibling.text().starts_with(' ')
            }
        })
    };
    let ascii = |character: char| matches!(character, ' ' | '\t' | '\r' | '\n');
    if flanked(node.prev_sibling(), true) {
        leading = leading.trim_start_matches(ascii).into();
    }
    if flanked(node.next_sibling(), false) {
        trailing = trailing.trim_end_matches(ascii).into();
    }
    (leading, trailing)
}
pub fn collapse_markdown_whitespace(root: &dom_query::NodeRef<'_>) {
    fn next<'a>(
        previous: Option<dom_query::NodeRef<'a>>,
        current: dom_query::NodeRef<'a>,
    ) -> Option<dom_query::NodeRef<'a>> {
        if previous
            .and_then(|node| node.parent())
            .is_some_and(|parent| parent.id == current.id)
            || current.node_name().as_deref() == Some("pre")
        {
            current.next_sibling().or_else(|| current.parent())
        } else {
            current
                .children()
                .first()
                .copied()
                .or_else(|| current.next_sibling())
                .or_else(|| current.parent())
        }
    }
    static ASCII_SPACE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[ \r\n\t]+").expect("literal pattern"));
    if root.children().is_empty() || root.node_name().as_deref() == Some("pre") {
        return;
    }
    let mut previous = None;
    let mut previous_text: Option<dom_query::NodeRef<'_>> = None;
    let mut keep_leading = false;
    let mut current = next(previous, *root);
    while let Some(node) = current {
        if node.id == root.id {
            break;
        }
        if node.is_text() {
            let mut text = ASCII_SPACE.replace_all(&node.text(), " ").into_owned();
            if previous_text.is_none_or(|node| node.text().ends_with(' '))
                && !keep_leading
                && text.starts_with(' ')
            {
                text.remove(0);
            }
            if text.is_empty() {
                current = node.next_sibling().or_else(|| node.parent());
                node.remove_from_parent();
                continue;
            }
            node.set_text(text);
            previous_text = Some(node);
        } else if node.is_element() {
            let name = node.node_name();
            let name = name.as_deref().unwrap_or("");
            if markdown_block(name) || name == "br" {
                if let Some(text) = previous_text {
                    text.set_text(text.text().strip_suffix(' ').unwrap_or(&text.text()));
                }
                previous_text = None;
                keep_leading = false;
            } else if markdown_void(name) || name == "pre" {
                previous_text = None;
                keep_leading = true;
            } else if previous_text.is_some() {
                keep_leading = false;
            }
        } else {
            current = node.next_sibling().or_else(|| node.parent());
            node.remove_from_parent();
            continue;
        }
        current = next(previous, node);
        previous = Some(node);
    }
    if let Some(node) = previous_text {
        let text = node.text();
        node.set_text(text.strip_suffix(' ').unwrap_or(&text));
        if node.text().is_empty() {
            node.remove_from_parent();
        }
    }
}
pub fn escape_markdown(text: &str) -> String {
    let mut value = text.replace('\\', "\\\\").replace('*', "\\*");
    if value.starts_with('-') {
        value.insert(0, '\\');
    }
    if value.starts_with("+ ") {
        value.insert(0, '\\');
    }
    if value.starts_with('=') {
        value.insert(0, '\\');
    }
    let hashes = value.bytes().take_while(|byte| *byte == b'#').count();
    if (1..=6).contains(&hashes) && value.as_bytes().get(hashes) == Some(&b' ') {
        value.insert(0, '\\');
    }
    value = value.replace('`', "\\`");
    if value.starts_with("~~~") {
        value.insert(0, '\\');
    }
    value = value.replace('[', "\\[").replace(']', "\\]");
    if value.starts_with('>') {
        value.insert(0, '\\');
    }
    value = value.replace('_', "\\_");
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0
        && value
            .get(digits..)
            .is_some_and(|rest| rest.starts_with(". "))
    {
        value.insert(digits, '\\');
    }
    value
}
pub fn escape_link_destination(destination: &str) -> String {
    let mut escaped = String::new();
    for character in destination.chars() {
        if matches!(character, '<' | '>' | '(' | ')') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    if escaped.contains(' ') {
        format!("<{escaped}>")
    } else {
        escaped
    }
}
pub fn push_markdown(output: &mut String, replacement: &str) {
    let left_len = output.trim_end_matches('\n').len();
    let right = replacement.trim_start_matches('\n');
    let newlines = (output.len() - left_len)
        .max(replacement.len() - right.len())
        .min(2);
    output.truncate(left_len);
    for _ in 0..newlines {
        output.push('\n');
    }
    output.push_str(right);
}
pub fn join_markdown(output: &str, replacement: &str) -> String {
    let mut joined = String::with_capacity(output.len() + replacement.len());
    joined.push_str(output);
    push_markdown(&mut joined, replacement);
    joined
}
pub fn html_fragment_to_markdown(root: &dom_query::NodeRef<'_>) -> String {
    fn ordered_start(value: &str) -> f64 {
        let value = value.trim_matches(js_whitespace);
        if value.is_empty() {
            return 0.;
        }
        for (prefix, radix) in [
            ("0x", 16),
            ("0X", 16),
            ("0b", 2),
            ("0B", 2),
            ("0o", 8),
            ("0O", 8),
        ] {
            if let Some(digits) = value.strip_prefix(prefix) {
                return if digits.is_empty() {
                    f64::NAN
                } else {
                    digits
                        .chars()
                        .try_fold(0., |number, character| {
                            character
                                .to_digit(radix)
                                .map(|digit| number * f64::from(radix) + f64::from(digit))
                        })
                        .unwrap_or(f64::NAN)
                };
            }
        }
        if value.contains("inf") {
            return f64::NAN;
        }
        value.parse().unwrap_or(f64::NAN)
    }
    fn process(parent: &dom_query::NodeRef<'_>, is_code: bool) -> String {
        let mut output = String::new();
        let is_ol = parent.node_name().as_deref() == Some("ol");
        let mut elem_idx: usize = 0;
        for node in parent.children() {
            let name = node.node_name();
            let name = name.as_deref().unwrap_or("");
            let code = is_code || name == "code";
            let replacement = if node.is_text() {
                if code {
                    node.text().into()
                } else {
                    escape_markdown(&node.text())
                }
            } else if node.is_element() {
                let ol_index = is_ol.then_some(elem_idx);
                elem_idx += 1;
                replace(&node, code, ol_index)
            } else {
                String::new()
            };
            push_markdown(&mut output, &replacement);
        }
        output
    }
    fn clean_attribute(value: &str) -> String {
        static BREAKS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?:\n+[\t-\r \u{00a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]*)+").expect("literal pattern")
        });
        BREAKS.replace_all(value, "\n").into_owned()
    }
    fn replace(node: &dom_query::NodeRef<'_>, is_code: bool, ol_index: Option<usize>) -> String {
        let name = node.node_name();
        let name = name.as_deref().unwrap_or("");
        let block = markdown_block(name);
        let (leading, trailing) = markdown_flanking(node);
        let mut content = process(node, is_code);
        if !leading.is_empty() || !trailing.is_empty() {
            content = content.trim_matches(js_whitespace).into();
        }
        let replacement = if markdown_blank(node) {
            if block { "\n\n".into() } else { String::new() }
        } else {
            match name {
                "p" => format!("\n\n{content}\n\n"),
                "br" => "  \n".into(),
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => format!(
                    "\n\n{} {content}\n\n",
                    "#".repeat(usize::from(name.as_bytes()[1] - b'0'))
                ),
                "blockquote" => format!(
                    "\n\n{}\n\n",
                    content
                        .trim_matches('\n')
                        .split('\n')
                        .map(|line| format!("> {line}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
                "ul" | "ol" => {
                    let nested = node.parent().is_some_and(|parent| {
                        parent.node_name().as_deref() == Some("li")
                            && parent
                                .element_children()
                                .last()
                                .is_some_and(|last| last.id == node.id)
                    });
                    if nested {
                        format!("\n{content}")
                    } else {
                        format!("\n\n{content}\n\n")
                    }
                }
                "li" => {
                    let mut prefix = "-   ".to_owned();
                    if let Some(parent) = node
                        .parent()
                        .filter(|parent| parent.node_name().as_deref() == Some("ol"))
                    {
                        let index = ol_index.unwrap_or(0);
                        let start = parent
                            .attr("start")
                            .filter(|value| !value.is_empty())
                            .map_or(1., |value| ordered_start(&value));
                        let number = start + index as f64;
                        let label = if number == f64::INFINITY {
                            "Infinity".into()
                        } else if number == f64::NEG_INFINITY {
                            "-Infinity".into()
                        } else if number == 0. {
                            "0".into()
                        } else if number.abs() >= 1e21 || number.abs() < 1e-6 {
                            let scientific = format!("{number:e}");
                            let (digits, exponent) =
                                scientific.split_once('e').expect("scientific exponent");
                            let exponent = exponent.parse::<i32>().expect("numeric exponent");
                            format!("{digits}e{exponent:+}")
                        } else {
                            number.to_string()
                        };
                        prefix = format!("{label}.  ");
                    }
                    let paragraph = content.ends_with('\n');
                    let content = format!(
                        "{}{}",
                        content.trim_matches('\n'),
                        if paragraph { "\n" } else { "" }
                    );
                    format!(
                        "{prefix}{}{}",
                        content.replace(
                            '\n',
                            &format!("\n{}", " ".repeat(prefix.encode_utf16().count()))
                        ),
                        if node.next_sibling().is_some() {
                            "\n"
                        } else {
                            ""
                        }
                    )
                }
                "pre"
                    if node
                        .children()
                        .first()
                        .is_some_and(|child| child.node_name().as_deref() == Some("code")) =>
                {
                    let child = node.children()[0];
                    let code = child.text();
                    let class = child.attr("class").unwrap_or_default();
                    let language = class
                        .match_indices("language-")
                        .find_map(|(index, _)| {
                            let value =
                                class[index + 9..].split(js_whitespace).next().unwrap_or("");
                            (!value.is_empty()).then_some(value)
                        })
                        .unwrap_or("");
                    let size = code
                        .split('\n')
                        .map(|line| line.bytes().take_while(|byte| *byte == b'`').count())
                        .filter(|size| *size >= 3)
                        .max()
                        .map_or(3, |size| size + 1);
                    let fence = "`".repeat(size);
                    format!(
                        "\n\n{fence}{language}\n{}\n{fence}\n\n",
                        code.strip_suffix('\n').unwrap_or(&code)
                    )
                }
                "hr" => "\n\n---\n\n".into(),
                "a" if node.attr("href").is_some_and(|value| !value.is_empty()) => {
                    let href = escape_link_destination(&node.attr("href").unwrap_or_default());
                    let title = clean_attribute(&node.attr("title").unwrap_or_default())
                        .replace('"', "\\\"");
                    format!(
                        "[{content}]({href}{})",
                        if title.is_empty() {
                            String::new()
                        } else {
                            format!(" \"{title}\"")
                        }
                    )
                }
                "em" | "i" => {
                    if content.trim_matches(js_whitespace).is_empty() {
                        String::new()
                    } else {
                        format!("*{content}*")
                    }
                }
                "strong" | "b" => {
                    if content.trim_matches(js_whitespace).is_empty() {
                        String::new()
                    } else {
                        format!("**{content}**")
                    }
                }
                "code"
                    if !(node
                        .parent()
                        .is_some_and(|parent| parent.node_name().as_deref() == Some("pre"))
                        && node.prev_sibling().is_none()
                        && node.next_sibling().is_none()) =>
                {
                    if content.is_empty() {
                        String::new()
                    } else {
                        let content = content.replace("\r\n", " ").replace(['\r', '\n'], " ");
                        let pad = content.starts_with('`')
                            || content.ends_with('`')
                            || (content.starts_with(' ')
                                && content.ends_with(' ')
                                && content.chars().any(|character| character != ' '));
                        let runs: Vec<_> = content
                            .split(|character| character != '`')
                            .filter(|run| !run.is_empty())
                            .map(str::len)
                            .collect();
                        let mut size = 1;
                        while runs.contains(&size) {
                            size += 1;
                        }
                        let delimiter = "`".repeat(size);
                        let space = if pad { " " } else { "" };
                        format!("{delimiter}{space}{content}{space}{delimiter}")
                    }
                }
                "img" => {
                    let src = escape_link_destination(&node.attr("src").unwrap_or_default());
                    let alt =
                        escape_markdown(&clean_attribute(&node.attr("alt").unwrap_or_default()));
                    let title = clean_attribute(&node.attr("title").unwrap_or_default())
                        .replace('"', "\\\"");
                    if src.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "![{alt}]({src}{})",
                            if title.is_empty() {
                                String::new()
                            } else {
                                format!(" \"{title}\"")
                            }
                        )
                    }
                }
                "script" | "style" | "noscript" | "iframe" | "object" | "embed" | "meta"
                | "link" => String::new(),
                _ => {
                    if block {
                        format!("\n\n{content}\n\n")
                    } else {
                        content
                    }
                }
            }
        };
        format!("{leading}{replacement}{trailing}")
    }
    let cloned = root.tree.clone();
    let root = dom_query::NodeRef::new(root.id, &cloned);
    collapse_markdown_whitespace(&root);
    process(&root, false)
        .trim_start_matches(['\t', '\r', '\n'])
        .trim_end_matches(js_whitespace)
        .into()
}
pub struct ReadableArticle {
    pub document: dom_query::Document,
    pub root: dom_query::NodeId,
    pub title: String,
    pub has_heading: bool,
}
pub fn extract_readable_article(
    web: &super::parse_web_document::WebDocument,
) -> Option<ReadableArticle> {
    if let Some(article) = extract_explicit_article(&web.document) {
        return Some(article);
    }
    let cloned = super::parse_web_document::apply_web_document_url(web.document.clone(), &web.url);
    reader_unwrap_noscript_images(&cloned.document);
    let (jsonld_title, jsonld_byline) = reader_jsonld(&cloned.document);
    cloned.document.select("script,noscript").remove();
    reader_prepare_document(&cloned.document);
    let (title, byline) = reader_metadata(
        &cloned.document,
        jsonld_title.as_deref(),
        jsonld_byline.as_deref(),
    );
    let article = reader_grab_article(&cloned.document, &title, byline.as_deref())?;
    if article.text().is_empty() {
        return None;
    }
    reader_fix_relative_uris(&article, &cloned.base_uri, &cloned.document_uri);
    reader_simplify_nested(article);
    reader_clean_classes(&article, &["page"]);
    let title = select_preferred_title(&cloned.document, &title);
    let has_heading = !dom_query::Selection::from(article)
        .select("h1,h2,h3,h4,h5,h6")
        .is_empty();
    let root = article.id;
    Some(ReadableArticle {
        document: cloned.document,
        root,
        title,
        has_heading,
    })
}
/// Below this much visible body text, a page that runs scripts is treated as an unrendered app shell.
const APP_SHELL_MAX_TEXT_LENGTH: usize = 200;

/// Removes every script element from rendered HTML. A page read through the user's browser has already
/// run its scripts, and inline bootstrap state (`window.__INITIAL_STATE__`) is where session tokens and
/// CSRF secrets sit; this drops that carrier before any format, including raw html, leaves the tool.
pub fn strip_scripts(html: &str, url: &str) -> String {
    let web = super::parse_web_document::parse_web_document(html, url);
    web.document.select("script").remove();
    format!(
        "<!doctype html>\n{}",
        web.document.select_single("html").html()
    )
}

/// Whether static HTML is a client-rendered app shell: it runs scripts and shows almost no text
/// before they run (an empty mount point, a noscript notice). Such a page needs a rendered read.
pub fn looks_like_app_shell(html: &str, url: &str) -> bool {
    let web = super::parse_web_document::parse_web_document(html, url);
    let runs_scripts = web.document.select("script").nodes().iter().any(|script| {
        let script_type = script
            .attr("type")
            .map(|value| value.trim_matches(js_whitespace).to_lowercase())
            .unwrap_or_default();
        matches!(
            script_type.as_str(),
            "" | "module" | "text/javascript" | "application/javascript"
        )
    });
    if !runs_scripts {
        return false;
    }
    let cloned = web.document.clone();
    let body = cloned.select_single("body");
    body.select("script, style, noscript, template, svg")
        .remove();
    normalize_plain_text(&body.text()).encode_utf16().count() < APP_SHELL_MAX_TEXT_LENGTH
}

pub fn html_to_markdown(html: &str, url: &str) -> String {
    let web = super::parse_web_document::parse_web_document(html, url);
    let article = extract_readable_article(&web);
    let root = if let Some(article) = &article {
        article.document.tree.get_unchecked(&article.root)
    } else {
        web.document.select("body").nodes()[0]
    };
    super::parse_web_document::normalize_web_urls(&dom_query::Selection::from(root), &web);
    let markdown = normalize_markdown(&html_fragment_to_markdown(&root));
    let Some(article) = article else {
        return markdown;
    };
    if article.title.is_empty()
        || article.has_heading
        || markdown.starts_with(&format!("# {}", article.title))
    {
        markdown
    } else {
        format!("# {}\n\n{markdown}", article.title)
            .trim_matches(js_whitespace)
            .to_owned()
    }
}
pub fn html_to_text(html: &str, url: &str) -> String {
    let web = super::parse_web_document::parse_web_document(html, url);
    let Some(article) = extract_readable_article(&web) else {
        return html_fragment_to_plain_text(&web.document.select("body").nodes()[0]);
    };
    let body = html_fragment_to_plain_text(&article.document.tree.get_unchecked(&article.root));
    if article.title.is_empty() || article.has_heading || body.starts_with(&article.title) {
        body
    } else {
        format!("{}\n\n{body}", article.title)
            .trim_matches(js_whitespace)
            .to_owned()
    }
}
pub fn extract_explicit_article(document: &dom_query::Document) -> Option<ReadableArticle> {
    for selector in [
        ".article_view",
        ".tt_article_useless_p_margin",
        ".entry-content",
        ".contents_style",
        ".post-content",
        ".article-content",
        ".content-article",
        "#content .contents_style",
    ] {
        let cloned = document.clone();
        let candidate = cloned.select_single(selector);
        let Some(root) = candidate.nodes().first() else {
            continue;
        };
        candidate.select("script, style, noscript, iframe, object, embed, meta, link, nav, aside, footer, .another_category, .area_related, .related, .revenue_unit_wrap, .adsbygoogle, .container_postbtn, .postbtn_like, .comments, .comment, .tagTrail, .sidebar").remove();
        if normalize_plain_text(&root.text()).encode_utf16().count() < 30 {
            continue;
        }
        let title = select_preferred_title(document, &document.select_single("head title").text());
        let has_heading = !candidate.select("h1, h2, h3, h4, h5, h6").is_empty();
        let root = root.id;
        return Some(ReadableArticle {
            document: cloned,
            root,
            title,
            has_heading,
        });
    }
    None
}
pub fn select_preferred_title(document: &dom_query::Document, fallback: &str) -> String {
    for selector in [
        ".tit_post",
        ".entry-title",
        ".post-title",
        ".article-title",
        "h1",
    ] {
        let title = normalize_plain_text(&document.select_single(selector).text());
        if !title.is_empty() {
            return title;
        }
    }
    normalize_plain_text(fallback)
}
pub fn html_fragment_to_plain_text(root: &dom_query::NodeRef<'_>) -> String {
    fn visit(node: &dom_query::NodeRef<'_>, output: &mut String, is_root: bool) {
        if node.is_text() {
            output.push_str(&node.text());
            return;
        }
        let name = node.node_name();
        let name = name.as_deref().unwrap_or("");
        if !is_root
            && matches!(
                name,
                "script" | "style" | "noscript" | "iframe" | "object" | "embed" | "meta" | "link"
            )
        {
            return;
        }
        if !is_root && name == "br" {
            output.push('\n');
            return;
        }
        let block = !is_root
            && matches!(
                name,
                "address"
                    | "article"
                    | "aside"
                    | "blockquote"
                    | "dd"
                    | "div"
                    | "dl"
                    | "dt"
                    | "figcaption"
                    | "figure"
                    | "footer"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "header"
                    | "hr"
                    | "li"
                    | "main"
                    | "nav"
                    | "ol"
                    | "p"
                    | "pre"
                    | "section"
                    | "table"
                    | "tbody"
                    | "tfoot"
                    | "thead"
                    | "tr"
                    | "ul"
            );
        if block {
            output.push('\n');
        }
        for child in node.children() {
            visit(&child, output, false);
        }
        if block || (!is_root && matches!(name, "td" | "th")) {
            output.push('\n');
        }
    }
    let mut output = String::new();
    visit(root, &mut output, true);
    normalize_plain_text(&output)
}
pub fn normalize_plain_text(text: &str) -> String {
    let spaces = WHITESPACE.replace_all(text, " ");
    let before = BEFORE_NEWLINE.replace_all(&spaces, "\n");
    let after = AFTER_NEWLINE.replace_all(&before, "\n");
    NEWLINES
        .replace_all(&after, "\n\n")
        .trim_matches(js_whitespace)
        .into()
}
pub fn normalize_markdown(markdown: &str) -> String {
    let normalized = markdown.replace("\r\n", "\n").replace('\r', "\n");
    let before = BEFORE_NEWLINE.replace_all(&normalized, "\n");
    let after = AFTER_NEWLINE.replace_all(&before, "\n");
    NEWLINES
        .replace_all(&after, "\n\n")
        .trim_matches(js_whitespace)
        .into()
}
pub(crate) fn js_whitespace(c: char) -> bool {
    matches!(c,'\u{0009}'..='\u{000d}'|'\u{0020}'|'\u{00a0}'|'\u{1680}'|'\u{2000}'..='\u{200a}'|'\u{2028}'|'\u{2029}'|'\u{202f}'|'\u{205f}'|'\u{3000}'|'\u{feff}')
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn converter_entrypoints_select_article_and_resolve_urls() {
        let html = "<title>Article title</title><div class='entry-content'><p>A sufficiently long explicit article paragraph for extraction.</p><a href='child'>Link</a></div><aside>noise</aside>";
        let markdown = html_to_markdown(html, "https://example.test/posts/a");
        assert!(markdown.starts_with("# Article title\n\n"));
        assert!(markdown.contains("[Link](https://example.test/posts/child)"));
        assert!(!markdown.contains("noise"));
        let text = html_to_text(html, "https://example.test/posts/a");
        assert!(text.starts_with("Article title\n\n"));
        assert!(!text.contains("https://"));
        let html = "<title>Fallback title</title><article><p>A readable fallback paragraph with enough words to pass the configured eighty character threshold in the reader.</p></article>";
        assert!(
            html_to_markdown(html, "https://example.test/").contains("readable fallback paragraph")
        );
        assert!(html_to_text(html, "https://example.test/").starts_with("Fallback title\n\n"));
    }
    #[test]
    fn reader_relative_uris_preserve_hashes_and_javascript_child_shapes() {
        let document = dom_query::Document::from(
            "<main><a href='#part'>hash</a><a href='javascript:x'>text</a><a href='javascript:x' class='drop'><b>bold</b> text</a><video poster='poster.png'><source src='movie.mp4'></video><img srcset='small.png 1x, large.png 2x'></main>",
        );
        reader_fix_relative_uris(
            &document.select("main").nodes()[0],
            "https://example.test/posts/a",
            "https://example.test/posts/a",
        );
        assert_eq!(document.select("a").length(), 1);
        assert_eq!(document.select("a").attr("href").as_deref(), Some("#part"));
        assert!(document.select("span").attr("class").is_none());
        assert_eq!(document.select("span b").text().as_ref(), "bold");
        assert_eq!(
            document.select("video").attr("poster").as_deref(),
            Some("https://example.test/posts/poster.png")
        );
        assert_eq!(
            document.select("img").attr("srcset").as_deref(),
            Some(
                "https://example.test/posts/small.png 1x, https://example.test/posts/large.png 2x"
            )
        );
    }
    #[test]
    fn reader_jsonld_selects_graph_headline_and_first_valid_metadata() {
        let document = dom_query::Document::from(
            r#"<title>A detailed headline with many words</title><script type='application/ld+json'>{"@context":"https://schema.org","@graph":[{"@type":"NewsArticle","name":"Site","headline":"A detailed headline with many words","author":[{"name":" One "},{"name":"Two"}]}]}</script><script type='application/ld+json'>{"@context":"https://schema.org","@type":"Article","name":"Later"}</script>"#,
        );
        assert_eq!(
            reader_jsonld(&document),
            (
                Some("A detailed headline with many words".into()),
                Some("One, Two".into())
            )
        );
    }
    #[test]
    fn reader_metadata_preserves_priority_first_property_and_entity_order() {
        let document = dom_query::Document::from(
            "<title>Fallback</title><meta property='og:title twitter:title' content='OG &amp;amp;#65;'><meta name='dc.title' content='DC'><meta property='article:author' content='https://example.test/author'>",
        );
        assert_eq!(reader_metadata(&document, None, None), ("DC".into(), None));
        assert_eq!(
            reader_metadata(&document, Some("JSON"), Some("Writer")),
            ("JSON".into(), Some("Writer".into()))
        );
        assert_eq!(
            reader_unescape_entities("&amp;#65; &#0; &#xD800; &AMP;"),
            "A � � &AMP;"
        );
    }
    #[test]
    fn reader_noscript_prepass_preserves_previous_image_sources() {
        let document = dom_query::Document::from(
            "<main><img id='empty'><img src='old.png' data-src='lazy.png'><noscript><img src='new.png'></noscript></main>",
        );
        reader_unwrap_noscript_images(&document);
        assert!(document.select("#empty").is_empty());
        assert_eq!(
            document.select("main > img").attr("src").as_deref(),
            Some("new.png")
        );
        assert_eq!(
            document
                .select("main > img")
                .attr("data-old-src")
                .as_deref(),
            Some("old.png")
        );
        assert_eq!(
            document.select("main > img").attr("data-src").as_deref(),
            Some("lazy.png")
        );
    }
    #[test]
    fn reader_grab_assembles_article_and_retries_short_unlikely_content() {
        let document = dom_query::Document::from(
            "<div class='sidebar'><p>A short fallback sentence.</p></div>",
        );
        reader_prepare_document(&document);
        let article = reader_grab_article(&document, "", None).unwrap();
        assert_eq!(
            reader_inner_text(&article, true),
            "A short fallback sentence."
        );
        assert_eq!(
            dom_query::Selection::from(article)
                .select("#readability-page-1")
                .length(),
            1
        );
    }
    #[test]
    fn reader_retry_keeps_source_byline_state_after_body_restore() {
        let document = dom_query::Document::from(
            "<title>Short</title><div class='author'>Writer</div><p>Short content.</p>",
        );
        reader_prepare_document(&document);
        let article = reader_grab_article(&document, "Short", None).unwrap();
        assert!(reader_inner_text(&article, true).contains("Writer"));
    }
    #[test]
    fn reader_article_preparation_preserves_video_and_top_share_candidate() {
        let document = dom_query::Document::from(
            "<main><section class='share'><p>Article</p><span class='share'>share buttons</span><iframe src='https://youtube.com/embed/x'></iframe><iframe src='https://invalid.test/x'></iframe><footer>footer</footer><h1 class='sidebar'>bad title</h1><h1>Good title</h1><img data-src='real.png'></section></main>",
        );
        reader_prepare_article(&document.select("main").nodes()[0], true, true);
        assert_eq!(document.select(".share").length(), 1);
        assert_eq!(document.select("iframe").length(), 1);
        assert!(document.select("footer,h1").is_empty());
        assert_eq!(document.select("h2").text().as_ref(), "Good title");
        assert_eq!(
            document.select("img").attr("src").as_deref(),
            Some("real.png")
        );
    }
    #[test]
    fn reader_nested_cleanup_copies_outer_attributes_and_preserves_readability_wrappers() {
        let document = dom_query::Document::from(
            "<main><div id='outer' class='outer'><section id='inner' class='inner'><p>text</p></section></div><div id='empty'></div><div id='readability-page-1'><div><p>page</p></div></div></main>",
        );
        reader_simplify_nested(document.select("main").nodes()[0]);
        assert!(document.select("#inner,#empty").is_empty());
        assert_eq!(
            document.select("#outer").nodes()[0].node_name().as_deref(),
            Some("section")
        );
        assert_eq!(
            document.select("#outer").attr("class").as_deref(),
            Some("outer")
        );
        assert_eq!(document.select("#readability-page-1 > div").length(), 1);
    }
    #[test]
    fn reader_conditional_cleanup_protects_tables_and_simple_image_lists() {
        let document = dom_query::Document::from(
            "<main><div id='links'><p><a href='x'>linked words only</a></p></div><div id='good'><p>Long readable text with sufficient density.</p></div><div id='protected' class='sidebar'><table summary='data'><tr><td>data</td></tr></table></div><ul><li><img src='x'></li><li><img src='y'></li></ul></main>",
        );
        let root = document.select("main").nodes()[0];
        let table = document.select("table").nodes()[0];
        reader_clean_conditionally(&root, "div", &[table.id], true);
        reader_clean_conditionally(&root, "ul", &[table.id], true);
        assert!(document.select("#links").is_empty());
        assert!(!document.select("#good,#protected,ul").is_empty());
        assert_eq!(document.select("#good,#protected,ul").length(), 3);
    }
    #[test]
    fn reader_lazy_images_replace_placeholders_and_create_figure_image() {
        let document = dom_query::Document::from(
            "<main><img id='placeholder' src='data:image/png;base64,a' data-src='real.png'><img id='svg' src='data:image/svg+xml;base64,a' data-src='real.png'><figure data-src='figure.jpg'></figure><picture data-srcset='small.png 1x, large.png 2x'></picture><img id='case' data-src='UPPER.PNG'></main>",
        );
        reader_fix_lazy_images(&document.select("main").nodes()[0]);
        assert_eq!(
            document.select("#placeholder").attr("src").as_deref(),
            Some("real.png")
        );
        assert_eq!(
            document.select("#svg").attr("src").as_deref(),
            Some("data:image/svg+xml;base64,a")
        );
        assert_eq!(
            document.select("figure img").attr("src").as_deref(),
            Some("figure.jpg")
        );
        assert_eq!(
            document.select("picture").attr("srcset").as_deref(),
            Some("small.png 1x, large.png 2x")
        );
        assert!(document.select("#case").attr("src").is_none());
    }
    #[test]
    fn reader_data_table_preserves_priority_and_decimal_span_prefixes() {
        for (html, expected) in [
            ("<table role='presentation'><th>x</th></table>", false),
            ("<table summary='data'><table></table></table>", true),
            (
                "<table><tr rowspan='  +3junk'><td colspan='4.5'>x</td></tr></table>",
                true,
            ),
            ("<table><tr rowspan='10'><td>x</td></tr></table>", false),
            ("<table><caption> </caption></table>", true),
        ] {
            let document = dom_query::Document::from(html);
            assert_eq!(
                reader_data_table(&document.select("table").nodes()[0]),
                expected
            );
        }
    }
    #[test]
    fn reader_finish_article_retains_media_and_unwraps_single_cell_tables() {
        let document = dom_query::Document::from(
            "<main><h1>Title</h1><p> </p><p><img src='x'></p><br> <p>text</p><table><tbody><tr><td id='cell'><em>inline</em></td></tr></tbody></table><table><tr><td><section>block</section></td></tr></table></main>",
        );
        reader_finish_article(&document.select("main").nodes()[0]);
        assert!(document.select("h1, br, table").is_empty());
        assert_eq!(document.select("h2").text().as_ref(), "Title");
        assert_eq!(document.select("p").length(), 3);
        assert_eq!(
            document.select("#cell").nodes()[0].node_name().as_deref(),
            Some("p")
        );
        assert_eq!(document.select("main > div").text().as_ref(), "block");
    }
    #[test]
    fn reader_title_preserves_short_fallback_and_separator_rules() {
        for (html, expected) in [
            (
                "<title>A long article title with words | Site</title>",
                "A long article title with words",
            ),
            ("<title>Short | Site</title>", "Short | Site"),
            (
                "<title>Site: A detailed article title with words</title>",
                "A detailed article title with words",
            ),
            (
                "<title>Short</title><h1>A detailed heading with enough words</h1>",
                "A detailed heading with enough words",
            ),
        ] {
            assert_eq!(
                reader_article_title(&dom_query::Document::from(html)),
                expected
            );
        }
    }
    #[test]
    fn reader_class_cleanup_preserves_duplicate_exact_names_and_svg_descendants() {
        let document = dom_query::Document::from(
            "<div class='page PAGE page other'><span class='keep page'>x</span><svg class='other'><g class='page'></g></svg></div>",
        );
        reader_clean_classes(&document.select("div").nodes()[0], &["page"]);
        assert_eq!(
            document.select("div").attr("class").as_deref(),
            Some("page page")
        );
        assert_eq!(
            document.select("span").attr("class").as_deref(),
            Some("page")
        );
        assert!(document.select("svg").attr("class").is_none());
        assert_eq!(document.select("g").attr("class").as_deref(), Some("page"));
    }
    #[test]
    fn reader_style_cleanup_skips_entire_svg_and_keeps_image_size() {
        let document = dom_query::Document::from(
            "<div style='color:red' align='left'><pre width='10' height='20' style='x'>code</pre><img width='10' height='20' style='x'><svg style='fill:red'><g style='x'></g></svg></div>",
        );
        reader_clean_styles(&document.select("div").nodes()[0]);
        assert!(document.select("div").attr("style").is_none());
        assert!(document.select("div").attr("align").is_none());
        assert!(document.select("pre").attr("width").is_none());
        assert!(document.select("pre").attr("height").is_none());
        assert_eq!(document.select("img").attr("width").as_deref(), Some("10"));
        assert!(document.select("img").attr("style").is_none());
        assert_eq!(
            document.select("svg").attr("style").as_deref(),
            Some("fill:red")
        );
        assert_eq!(document.select("g").attr("style").as_deref(), Some("x"));
    }
    #[test]
    fn reader_gather_moves_scored_and_sentence_siblings_in_original_order() {
        let document = dom_query::Document::from(
            "<main><p>Intro.</p><pre id='top' class='keep'>Code</pre><p>not a sentence</p><section id='scored'>Content</section></main>",
        );
        let top = document.select("#top").nodes()[0];
        let scored = document.select("#scored").nodes()[0];
        let article = reader_gather_siblings(top, 100., &[(scored.id, 20.)]);
        assert_eq!(
            article.inner_html().as_ref(),
            "<p>Intro.</p><div id=\"top\" class=\"keep\">Code</div><section id=\"scored\">Content</section>"
        );
        assert!(article.parent().is_none());
        assert_eq!(document.select("main").text().as_ref(), "not a sentence");
    }
    #[test]
    fn reader_refinement_joins_close_candidates_at_shared_parent() {
        let document = dom_query::Document::from(
            "<main><section><p id='a'>a</p><p id='b'>b</p><p id='c'>c</p><p id='d'>d</p></section><aside>x</aside></main>",
        );
        let nodes: Vec<_> = ["#a", "#b", "#c", "#d"]
            .iter()
            .map(|selector| document.select(selector).nodes()[0])
            .collect();
        let scores: Vec<_> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.id, 100. - index as f64))
            .collect();
        let top = reader_refine_candidate(nodes[0], &scores, &scores, true);
        assert_eq!(top.node_name().as_deref(), Some("section"));
    }
    #[test]
    fn reader_preparation_filters_mutable_tree_and_extracts_nested_author() {
        let document = dom_query::Document::from(
            "<h1>Article title</h1><h1>Article title</h1><div class='author'>By <span itemprop='name'>Writer</span></div><div hidden>hidden</div><div class='sidebar'>noise</div><div id='text'>Content</div><section></section>",
        );
        let (elements, byline) = reader_prepare_nodes(
            document.select("html").nodes()[0],
            "Article title",
            true,
            None,
        );
        assert_eq!(byline.as_deref(), Some("Writer"));
        assert_eq!(document.select("h1").length(), 1);
        assert!(
            document
                .select(".author, [hidden], .sidebar, section")
                .is_empty()
        );
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0].text().as_ref(), "Content");
        assert_eq!(elements[0].node_name().as_deref(), Some("p"));
    }
    #[test]
    fn reader_visibility_preserves_linkedom_style_case_and_last_nonempty_value() {
        for (style, visible) in [
            ("display:none", false),
            ("display:none;display:block", true),
            ("display:none;display:", false),
            ("DISPLAY:none", true),
            ("display:none !important", true),
            ("visibility:hidden", false),
        ] {
            let document = dom_query::Document::from(format!("<div style='{style}'></div>"));
            assert_eq!(
                reader_probably_visible(&document.select("div").nodes()[0]),
                visible
            );
        }
        let document = dom_query::Document::from(
            "<div id='hidden' hidden='false'></div><div id='aria' aria-hidden='true'></div><div id='math' aria-hidden='true' class='fallback-image'></div>",
        );
        assert!(!reader_probably_visible(
            &document.select("#hidden").nodes()[0]
        ));
        assert!(!reader_probably_visible(
            &document.select("#aria").nodes()[0]
        ));
        assert!(reader_probably_visible(
            &document.select("#math").nodes()[0]
        ));
    }
    #[test]
    fn reader_unlikely_candidates_preserve_source_exceptions_and_role_case() {
        let document = dom_query::Document::from(
            "<div id='plain'></div><a id='anchor'></a><div id='role' role='navigation'></div><div id='case' role='Navigation'></div><code><span id='protected'></span></code>",
        );
        let plain = document.select("#plain");
        assert!(reader_unlikely_candidate(&plain.nodes()[0], "sidebar"));
        assert!(!reader_unlikely_candidate(
            &plain.nodes()[0],
            "sidebar article"
        ));
        assert!(!reader_unlikely_candidate(
            &document.select("#anchor").nodes()[0],
            "sidebar"
        ));
        assert!(reader_unlikely_candidate(
            &document.select("#role").nodes()[0],
            "article"
        ));
        assert!(!reader_unlikely_candidate(
            &document.select("#case").nodes()[0],
            "article"
        ));
        assert!(!reader_unlikely_candidate(
            &document.select("#protected").nodes()[0],
            "sidebar"
        ));
    }
    #[test]
    fn reader_byline_preserves_attribute_case_and_utf16_limit() {
        let document = dom_query::Document::from(format!(
            "<p id='rel' rel='author'>Name</p><p id='case' rel='AUTHOR'>Name</p><p id='prop' itemprop='coauthor'>Name</p><p id='limit'>{}</p><p id='short'>{}</p>",
            "😀".repeat(50),
            "😀".repeat(49)
        ));
        assert!(reader_valid_byline(&document.select("#rel").nodes()[0], ""));
        assert!(!reader_valid_byline(
            &document.select("#case").nodes()[0],
            ""
        ));
        assert!(reader_valid_byline(
            &document.select("#prop").nodes()[0],
            ""
        ));
        assert!(!reader_valid_byline(
            &document.select("#limit").nodes()[0],
            "AUTHOR"
        ));
        assert!(reader_valid_byline(
            &document.select("#short").nodes()[0],
            "AUTHOR"
        ));
    }
    #[test]
    fn reader_similarity_keeps_ascii_word_and_directional_distance_semantics() {
        assert_eq!(reader_text_similarity("same title", "same title"), 1.);
        assert_eq!(reader_text_similarity("한글", "한글"), 0.);
        assert_eq!(reader_text_similarity("a", "a b"), 1. - 1. / 3.);
        assert_eq!(reader_text_similarity("a b", "a"), 1.);
        assert_eq!(reader_text_similarity("Title_name", "title_name"), 1.);
        let document = dom_query::Document::from("<h1>same title</h1><h3>same title</h3>");
        assert!(reader_header_duplicates_title(
            &document.select("h1").nodes()[0],
            "same title"
        ));
        assert!(!reader_header_duplicates_title(
            &document.select("h3").nodes()[0],
            "same title"
        ));
    }
    #[test]
    fn reader_depth_first_traversal_skips_text_and_survives_removal() {
        let document = dom_query::Document::from(
            "<main id='root'>text<div id='removed'><span id='skip'>child</span></div><section id='next'><b id='last'>child</b></section></main>",
        );
        let root = document.select("#root").nodes()[0];
        let removed = reader_next_node(root, false).unwrap();
        assert_eq!(removed.attr("id").as_deref(), Some("removed"));
        let next = reader_next_node(removed, true).unwrap();
        removed.remove_from_parent();
        assert_eq!(next.attr("id").as_deref(), Some("next"));
        let last = reader_next_node(next, false).unwrap();
        assert_eq!(last.attr("id").as_deref(), Some("last"));
        assert!(reader_next_node(last, false).is_none());
    }
    #[test]
    fn reader_document_preparation_removes_styles_and_preserves_font_attributes() {
        let document = dom_query::Document::from(
            "<style>bad</style><div><font color='red'>text</font><br><br>after<style>bad</style></div>",
        );
        reader_prepare_document(&document);
        assert!(document.select("style, font").is_empty());
        assert_eq!(
            document.select("span").attr("color").as_deref(),
            Some("red")
        );
        assert_eq!(document.select("span").text().as_ref(), "text");
        assert_eq!(document.select("p").text().as_ref(), "after");
    }
    #[test]
    fn reader_break_chains_create_paragraphs_until_next_chain_or_block() {
        let document = dom_query::Document::from(
            "<div id='root'>foo<br>bar<br> <br><br>abc <em>inline</em> <br><br>last<section>block</section></div>",
        );
        reader_replace_breaks(&document.select("#root").nodes()[0]);
        assert_eq!(
            document.select("#root").inner_html().as_ref(),
            "foo<br>bar<p> abc <em>inline</em></p><p>last</p><section>block</section>"
        );
    }
    #[test]
    fn reader_break_chain_renames_parent_paragraph_and_drops_break_attributes() {
        let document =
            dom_query::Document::from("<p id='root'>before<br class='ignored'><br>after</p>");
        reader_replace_breaks(&document.select("#root").nodes()[0]);
        assert_eq!(
            document.select("#root").nodes()[0].node_name().as_deref(),
            Some("div")
        );
        assert_eq!(
            document.select("#root").inner_html().as_ref(),
            "before<p>after</p>"
        );
    }
    #[test]
    fn reader_div_preparation_groups_inline_runs_around_blocks() {
        let document = dom_query::Document::from(
            "<div id='root'>one <em>two</em> <br><section>block</section> three <strong>four</strong> </div>",
        );
        let node = document.select("#root").nodes()[0];
        reader_prepare_div(node);
        assert_eq!(
            document.select("#root").inner_html().as_ref(),
            "<p>one <em>two</em></p><section>block</section><p> three <strong>four</strong> </p>"
        );
    }
    #[test]
    fn reader_div_preparation_replaces_single_paragraph_only_below_density_limit() {
        let document = dom_query::Document::from(
            "<div id='plain'>text</div><div id='linked'><p><a href='x'>linked</a></p></div>",
        );
        let node = document.select("#plain").nodes()[0];
        let result = reader_prepare_div(node);
        assert_eq!(result.node_name().as_deref(), Some("p"));
        assert!(document.select("#plain").is_empty());
        assert_eq!(result.text().as_ref(), "text");
        reader_prepare_div(document.select("#linked").nodes()[0]);
        assert_eq!(
            document.select("#linked").nodes()[0].node_name().as_deref(),
            Some("div")
        );
    }
    #[test]
    fn reader_phrasing_recurses_only_for_conditional_inline_tags() {
        let document = dom_query::Document::from(
            "<a id='inline'><strong>x</strong></a><a id='block'><div>x</div></a><span id='span'><div>x</div></span><a id='comment'><!--comment--></a>",
        );
        assert!(reader_is_phrasing(&document.select("#inline").nodes()[0]));
        assert!(!reader_is_phrasing(&document.select("#block").nodes()[0]));
        assert!(reader_is_phrasing(&document.select("#span").nodes()[0]));
        assert!(!reader_is_phrasing(&document.select("#comment").nodes()[0]));
        assert!(reader_has_child_block(&document.select("#span").nodes()[0]));
    }
    #[test]
    fn reader_whitespace_treats_breaks_but_not_empty_elements_as_space() {
        let document =
            dom_query::Document::from("<div> \u{feff}<br><span></span><!--comment--></div>");
        let nodes = document.select("div").nodes()[0].children();
        assert!(reader_is_whitespace(&nodes[0]));
        assert!(reader_is_whitespace(&nodes[1]));
        assert!(!reader_is_whitespace(&nodes[2]));
        assert!(!reader_is_whitespace(&nodes[3]));
    }
    #[test]
    fn reader_single_tag_preserves_source_trailing_whitespace_content_rule() {
        let document = dom_query::Document::from(
            "<div id='single'> <p>x</p> </div><div id='content'>text<p>x</p></div><div id='trailing'>text <p>x</p></div><div id='multiple'><p>x</p><p>y</p></div>",
        );
        assert!(reader_has_single_tag(
            &document.select("#single").nodes()[0],
            "p"
        ));
        assert!(!reader_has_single_tag(
            &document.select("#content").nodes()[0],
            "p"
        ));
        assert!(reader_has_single_tag(
            &document.select("#trailing").nodes()[0],
            "p"
        ));
        assert!(!reader_has_single_tag(
            &document.select("#multiple").nodes()[0],
            "p"
        ));
    }
    #[test]
    fn reader_empty_element_uses_descendant_break_count_not_void_count() {
        let document = dom_query::Document::from(
            "<div id='breaks'><br><hr></div><div id='image'><img src='x'></div><div id='nested'><span><br></span></div><div id='text'>x</div>",
        );
        assert!(reader_element_without_content(
            &document.select("#breaks").nodes()[0]
        ));
        assert!(!reader_element_without_content(
            &document.select("#image").nodes()[0]
        ));
        assert!(reader_element_without_content(
            &document.select("#nested").nodes()[0]
        ));
        assert!(!reader_element_without_content(
            &document.select("#text").nodes()[0]
        ));
    }
    #[test]
    fn reader_text_density_counts_nested_selected_tags_separately() {
        let document = dom_query::Document::from(
            "<div id='root'>a<span>😀<span>b</span></span><p>cc</p></div>",
        );
        let root = document.select("#root");
        assert_eq!(reader_text_density(&root.nodes()[0], &["span"]), 4. / 6.);
        assert_eq!(reader_text_density(&root.nodes()[0], &["div"]), 0.);
        let empty = dom_query::Document::from("<div></div>");
        assert_eq!(
            reader_text_density(&empty.select("div").nodes()[0], &["span"]),
            0.
        );
    }
    #[test]
    fn reader_sibling_selection_preserves_exact_length_and_score_boundaries() {
        let document = dom_query::Document::from(format!(
            "<div id='top' class='article'></div><div id='same' class='article'></div><p id='short'>Sentence.</p><p id='exact'>{}</p><p id='long'>{}</p><p id='linked'><a href='x'>Sentence.</a></p>",
            "x".repeat(80),
            "x".repeat(81)
        ));
        let top = document.select("#top");
        let top = &top.nodes()[0];
        assert!(reader_include_sibling(top, top, 50., None));
        assert!(reader_include_sibling(
            &document.select("#same").nodes()[0],
            top,
            50.,
            Some(0.)
        ));
        assert!(!reader_include_sibling(
            &document.select("#same").nodes()[0],
            top,
            50.,
            None
        ));
        assert!(reader_include_sibling(
            &document.select("#short").nodes()[0],
            top,
            50.,
            None
        ));
        assert!(!reader_include_sibling(
            &document.select("#exact").nodes()[0],
            top,
            50.,
            None
        ));
        assert!(reader_include_sibling(
            &document.select("#long").nodes()[0],
            top,
            50.,
            None
        ));
        assert!(!reader_include_sibling(
            &document.select("#linked").nodes()[0],
            top,
            50.,
            None
        ));
    }
    #[test]
    fn reader_top_candidates_keep_equal_score_encounter_order_and_limit() {
        let document = dom_query::Document::from(
            "<div></div><div></div><div></div><div></div><div></div><div></div><div></div>",
        );
        let nodes = document.select("div");
        let candidates: Vec<_> = nodes
            .nodes()
            .iter()
            .zip([1., 3., 3., 2., 0., 4., 3.])
            .map(|(node, score)| (node.id, score))
            .collect();
        let top = reader_top_candidates(&candidates);
        assert_eq!(
            top,
            vec![
                candidates[5],
                candidates[1],
                candidates[2],
                candidates[6],
                candidates[3]
            ]
        );
    }
    #[test]
    fn reader_candidate_scores_propagate_in_encounter_order() {
        let document = dom_query::Document::from(
            "<main><section><div><p>Paragraph contains enough text, with a comma.</p><p>tiny</p></div></section></main>",
        );
        let paragraphs = document.select("p");
        let scores = score_reader_candidates(paragraphs.nodes(), false);
        let names: Vec<_> = scores
            .iter()
            .map(|(id, _)| {
                dom_query::NodeRef::new(*id, &document.tree)
                    .node_name()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(names, vec!["div", "section", "main", "body"]);
        for ((_, actual), expected) in scores.iter().zip([8., 1.5, 0.5, 1. / 3.]) {
            assert!((actual - expected).abs() < 1e-12);
        }
    }
    #[test]
    fn reader_candidate_scores_skip_short_text_and_scale_link_density() {
        let document = dom_query::Document::from(
            "<div><p><a href='https://example.test'>All linked text sufficiently long to score.</a></p></div><section><p>short</p></section>",
        );
        let scores = score_reader_candidates(document.select("p").nodes(), true);
        assert_eq!(scores[0].1, 0.);
        assert!(scores[1].1 > 0.);
        assert_eq!(scores.len(), 2);
    }
    #[test]
    fn reader_inner_text_collapses_runs_but_preserves_single_whitespace() {
        let document =
            dom_query::Document::from("<p> one\ttwo\nthree  four\u{00a0}\u{00a0}five </p>");
        let node = document.select("p");
        assert_eq!(
            reader_inner_text(&node.nodes()[0], true),
            "one\ttwo\nthree four five"
        );
        assert_eq!(
            reader_inner_text(&node.nodes()[0], false),
            "one\ttwo\nthree  four\u{00a0}\u{00a0}five"
        );
    }
    #[test]
    fn reader_density_weights_hash_links_and_utf16_lengths() {
        let document =
            dom_query::Document::from("<p>😀<a href='#local'>😀</a><a href='#'>xx</a></p>");
        assert!((reader_link_density(&document.select("p").nodes()[0]) - 2.6 / 6.).abs() < 1e-12);
        let empty = dom_query::Document::from("<p></p>");
        assert_eq!(reader_link_density(&empty.select("p").nodes()[0]), 0.);
    }
    #[test]
    fn reader_initial_scores_apply_class_and_id_independently() {
        let document = dom_query::Document::from(
            "<div id='main' class='article comment'></div><h2 id='sidebar'></h2>",
        );
        assert_eq!(
            reader_initial_score(&document.select("div").nodes()[0], true),
            30
        );
        assert_eq!(
            reader_initial_score(&document.select("h2").nodes()[0], true),
            -30
        );
        assert_eq!(
            reader_initial_score(&document.select("div").nodes()[0], false),
            5
        );
    }
    #[test]
    fn ordered_start_uses_javascript_number_coercion() {
        for (start, prefix) in [
            (" ", "0.  "),
            ("0x10", "16.  "),
            ("0b11", "3.  "),
            ("Infinity", "Infinity.  "),
            ("inf", "NaN.  "),
            ("1e21", "1e+21.  "),
            ("1e-7", "1e-7.  "),
        ] {
            let document =
                dom_query::Document::from(format!("<ol start='{start}'><li>x</li></ol>"));
            assert!(
                html_fragment_to_markdown(&document.select("body").nodes()[0]).starts_with(prefix)
            );
        }
    }
    #[test]
    fn fenced_language_skips_empty_first_class_match() {
        let document =
            dom_query::Document::from("<pre><code class='language- language-rust'>x</code></pre>");
        assert!(
            html_fragment_to_markdown(&document.select("body").nodes()[0]).starts_with("```rust\n")
        );
    }
    #[test]
    fn recursive_markdown_rules_preserve_source_tree() {
        let document = dom_query::Document::from(
            "<h2>Heading</h2><p>one <em>two</em> <strong>three</strong><br>four</p><hr>",
        );
        let before = document.html();
        let output = html_fragment_to_markdown(&document.select("body").nodes()[0]);
        assert!(output.starts_with("## Heading\n\n"));
        assert!(output.contains("*two* **three**  \nfour"));
        assert!(output.ends_with("\n\n---"));
        assert_eq!(document.html(), before);
    }
    #[test]
    fn recursive_markdown_lists_keep_ordered_start_and_nested_indentation() {
        let document = dom_query::Document::from(
            "<ol start='3'><li>First</li><li><p>Second</p><ul><li>Nested</li></ul></li></ol>",
        );
        let output = html_fragment_to_markdown(&document.select("body").nodes()[0]);
        assert!(output.starts_with("3.  First\n4.  Second"));
        assert!(output.contains("\n    -   Nested"));
    }
    #[test]
    fn recursive_markdown_code_expands_fence_and_pads_backtick_edges() {
        let document = dom_query::Document::from(
            "<pre><code class='language-rust'>a\n```\nb\n</code></pre><p><code>`x`</code></p>",
        );
        let output = html_fragment_to_markdown(&document.select("body").nodes()[0]);
        assert!(output.starts_with("````rust\na\n```\nb\n````"));
        assert!(output.ends_with("`` `x` ``"));
    }
    #[test]
    fn recursive_markdown_links_and_images_escape_attributes() {
        let document = dom_query::Document::from(
            "<p><a href='a(b)' title='a &quot;b&quot;'>Link</a><img src='a b' alt='[x]'></p>",
        );
        let output = html_fragment_to_markdown(&document.select("body").nodes()[0]);
        assert!(output.contains("[Link](a\\(b\\) \"a \\\"b\\\"\")"));
        assert!(output.contains("![\\[x\\]](<a b>)"));
    }
    #[test]
    fn markdown_blank_keeps_void_and_meaningful_descendants() {
        let document = dom_query::Document::from(
            "<div id='blank'> \t </div><div id='image'><img src='x'></div><div id='link'><a href='x'></a></div>",
        );
        assert!(markdown_blank(&document.select("#blank").nodes()[0]));
        assert!(!markdown_blank(&document.select("#image").nodes()[0]));
        assert!(!markdown_blank(&document.select("#link").nodes()[0]));
    }
    #[test]
    fn markdown_flanking_drops_only_neighbor_ascii_space() {
        let document = dom_query::Document::from(
            "<div>left <em id='inline'> \u{00a0}middle\u{00a0} </em> right<p id='block'> block </p><span id='blank'> \t </span></div>",
        );
        assert_eq!(
            markdown_flanking(&document.select("#inline").nodes()[0]),
            ("\u{00a0}".into(), "\u{00a0}".into())
        );
        assert_eq!(
            markdown_flanking(&document.select("#block").nodes()[0]),
            (String::new(), String::new())
        );
        assert_eq!(
            markdown_flanking(&document.select("#blank").nodes()[0]),
            (" \t ".into(), String::new())
        );
    }
    #[test]
    fn markdown_whitespace_collapses_across_inline_nodes_and_block_edges() {
        let document = dom_query::Document::from(
            "<div id='root'>  one <em>  two </em> three  <p> four\n five </p> six </div>",
        );
        let root = document.select("#root");
        collapse_markdown_whitespace(&root.nodes()[0]);
        assert_eq!(
            root.inner_html().as_ref(),
            "one <em>two </em>three<p>four five</p>six"
        );
    }
    #[test]
    fn markdown_whitespace_keeps_pre_and_void_spacing_and_removes_comments() {
        let document = dom_query::Document::from(
            "<div id='root'>one <img src='x'> two<!--comment--><pre>  code\n  x </pre> end </div>",
        );
        let root = document.select("#root");
        collapse_markdown_whitespace(&root.nodes()[0]);
        assert_eq!(root.text().as_ref(), "one  two  code\n  x end");
        assert!(!root.inner_html().contains("comment"));
        assert_eq!(root.select("pre").text().as_ref(), "  code\n  x ");
    }
    #[test]
    fn markdown_escape_order_preserves_text_node_semantics() {
        assert_eq!(escape_markdown("\\ * [x] _ `"), "\\\\ \\* \\[x\\] \\_ \\`");
        for (input, expected) in [
            ("-item", "\\-item"),
            ("+ item", "\\+ item"),
            ("+item", "+item"),
            ("===", "\\==="),
            ("### heading", "\\### heading"),
            ("####### heading", "####### heading"),
            ("~~~code", "\\~~~code"),
            ("123. item", "123\\. item"),
            ("a\n- item", "a\n- item"),
        ] {
            assert_eq!(escape_markdown(input), expected);
        }
    }
    #[test]
    fn inline_link_destinations_escape_delimiters_before_space_wrapping() {
        assert_eq!(
            escape_link_destination("https://example.test/a(b)"),
            "https://example.test/a\\(b\\)"
        );
        assert_eq!(escape_link_destination("a <b>"), "<a \\<b\\>>");
        assert_eq!(escape_link_destination("a\tb"), "a\tb");
    }
    #[test]
    fn markdown_join_uses_maximum_boundary_newlines_capped_at_two() {
        for (left, right, expected) in [
            ("a\n", "\nb", "a\nb"),
            ("a\n\n\n", "\nb", "a\n\nb"),
            ("a", "\n\nb", "a\n\nb"),
            ("a ", " b", "a  b"),
            ("", "b", "b"),
        ] {
            assert_eq!(join_markdown(left, right), expected);
        }
    }
    #[test]
    fn explicit_selector_priority_skips_missing_and_short_candidates() {
        let document = dom_query::Document::from(
            "<div class='article_view'>short</div><div class='entry-content'>Chosen entry content has at least thirty characters.</div><div class='post-content'>Later post content is sufficiently long too.</div>",
        );
        let article = extract_explicit_article(&document).unwrap();
        assert!(
            html_fragment_to_plain_text(&dom_query::NodeRef::new(
                article.root,
                &article.document.tree
            ))
            .starts_with("Chosen entry")
        );
    }
    #[test]
    fn explicit_selection_removes_noise_and_keeps_original() {
        let document = dom_query::Document::from(
            "<title>Fallback</title><h1 class='tit_post'> Preferred title </h1><div class='article_view'><p>Article text with enough characters for selection.</p><nav>nav noise</nav><div class='comments'>comment noise</div></div>",
        );
        let original = document.html();
        let article = extract_explicit_article(&document).unwrap();
        let text = html_fragment_to_plain_text(&dom_query::NodeRef::new(
            article.root,
            &article.document.tree,
        ));
        assert!(!text.contains("noise"));
        assert_eq!(article.title, "Preferred title");
        assert!(!article.has_heading);
        assert_eq!(document.html(), original);
    }
    #[test]
    fn explicit_threshold_counts_utf16_and_heading_descendants() {
        let document = dom_query::Document::from(format!(
            "<div class='post-content'><h2>{}</h2></div>",
            "😀".repeat(15)
        ));
        let article = extract_explicit_article(&document).unwrap();
        assert!(article.has_heading);
        assert!(
            extract_explicit_article(&dom_query::Document::from(format!(
                "<div class='post-content'>{}</div>",
                "😀".repeat(14)
            )))
            .is_none()
        );
    }
    #[test]
    fn title_selection_uses_first_match_then_next_selector_then_fallback() {
        let document = dom_query::Document::from(
            "<div class='tit_post'> </div><div class='tit_post'>ignored second match</div><div class='entry-title'> Entry  title </div><h1>Heading</h1>",
        );
        assert_eq!(select_preferred_title(&document, "fallback"), "Entry title");
        assert_eq!(
            select_preferred_title(
                &dom_query::Document::from("<p>body</p>"),
                " fallback\t title "
            ),
            "fallback title"
        );
    }
    #[test]
    fn fragment_plain_text_preserves_source_block_and_cell_breaks() {
        let document = dom_query::Document::from(
            "<div id='root'><p>one <strong>two</strong><br>three</p><table><tr><th>A</th><td>B</td></tr><tr><td>C</td><td>D</td></tr></table><p>last</p></div>",
        );
        assert_eq!(
            html_fragment_to_plain_text(&document.select("#root").nodes()[0]),
            "one two\nthree\n\nA\nB\n\nC\nD\n\nlast"
        );
    }
    #[test]
    fn fragment_plain_text_removes_noise_without_mutating_source() {
        let document = dom_query::Document::from(
            "<div id='root'>before<script>unwanted</script><style>bad</style><iframe>bad</iframe><object>bad</object><embed><p>after &amp; end</p><!--not text--></div>",
        );
        let before = document.select("#root").html();
        assert_eq!(
            html_fragment_to_plain_text(&document.select("#root").nodes()[0]),
            "before\nafter & end"
        );
        assert_eq!(document.select("#root").html(), before);
    }
    #[test]
    fn fragment_plain_text_does_not_add_root_element_breaks() {
        let document = dom_query::Document::from("<div id='root'>one <span>two</span> three</div>");
        assert_eq!(
            html_fragment_to_plain_text(&document.select("#root").nodes()[0]),
            "one two three"
        );
    }
    #[test]
    fn plain_normalization_keeps_two_newlines() {
        assert_eq!(
            normalize_plain_text("\u{feff} one\t two \n  three\n\n\n\n four \u{feff}"),
            "one two\nthree\n\nfour"
        );
    }
    #[test]
    fn markdown_normalizes_carriage_return_but_not_inline_space() {
        assert_eq!(
            normalize_markdown(" one   two\r\n  three\r\r\r four "),
            "one   two\nthree\n\nfour"
        );
    }
    #[test]
    fn javascript_does_not_trim_next_line_character() {
        assert_eq!(
            normalize_plain_text("\u{0085}x\u{0085}"),
            "\u{0085}x\u{0085}"
        );
    }
    #[test]
    fn push_markdown_matches_legacy_join_markdown_on_edge_cases() {
        fn legacy_join_markdown(output: &str, replacement: &str) -> String {
            let left = output.trim_end_matches('\n');
            let right = replacement.trim_start_matches('\n');
            let newlines = (output.len() - left.len())
                .max(replacement.len() - right.len())
                .min(2);
            format!("{left}{}{right}", "\n".repeat(newlines))
        }

        let fragments = [
            "",
            " ",
            "   ",
            "\t",
            "\n",
            "\n\n",
            "\n\n\n",
            "\n\n\n\n",
            "alpha",
            "alpha\n",
            "alpha\n\n\n",
            "\nbeta",
            "\n\n\nbeta",
            "\n\n  spaced  \n\n\n",
            "한글😀\n\n\n",
            "\n\n\n🚀끝",
        ];

        for &left in &fragments {
            for &right in &fragments {
                let expected = legacy_join_markdown(left, right);
                let mut in_place = left.to_owned();
                push_markdown(&mut in_place, right);
                assert_eq!(in_place, expected, "push_markdown({left:?}, {right:?})");
                assert_eq!(
                    join_markdown(left, right),
                    expected,
                    "join_markdown({left:?}, {right:?})"
                );
            }
        }

        let mut folded_legacy = String::new();
        let mut folded_push = String::new();
        for &chunk in &fragments {
            folded_legacy = legacy_join_markdown(&folded_legacy, chunk);
            push_markdown(&mut folded_push, chunk);
            assert_eq!(folded_push, folded_legacy);
        }
    }
    #[test]
    fn html_fragment_to_markdown_parity_10000_paragraphs() {
        use std::fmt::Write as _;

        let count = 10_000usize;
        let mut html = String::with_capacity(count * 36 + 32);
        html.push_str("<div id=\"root\">");
        for i in 0..count {
            let _ = write!(html, "<p>Paragraph {i} body.</p>");
        }
        html.push_str("</div>");

        let doc = dom_query::Document::from(html.as_str());
        let root = doc.select("#root").nodes()[0];
        let actual = html_fragment_to_markdown(&root);

        let mut expected = String::with_capacity(count * 24);
        for i in 0..count {
            if i > 0 {
                expected.push_str("\n\n");
            }
            let _ = write!(expected, "Paragraph {i} body.");
        }
        assert_eq!(actual, expected);
    }
    #[test]
    fn html_fragment_to_markdown_parity_5000_ol_with_start_and_interleaved_nodes() {
        use std::fmt::Write as _;

        let count = 5_000usize;
        let mut html = String::with_capacity(count * 48 + 64);
        html.push_str("<div id=\"root\"><ol start=\"42\">");
        for i in 0..count {
            if i % 3 == 0 {
                html.push_str("   \n  ");
            }
            if i % 5 == 0 {
                let _ = write!(html, "<!-- comment {i} -->");
            }
            let _ = write!(html, "<li>Item {i}</li>");
        }
        html.push_str("<!-- trailing --></ol></div>");

        let doc = dom_query::Document::from(html.as_str());
        let root = doc.select("#root").nodes()[0];
        let actual = html_fragment_to_markdown(&root);

        let mut expected = String::with_capacity(count * 20);
        for i in 0..count {
            if i > 0 {
                expected.push('\n');
            }
            let num = 42 + i;
            let _ = write!(expected, "{num}.  Item {i}");
        }
        assert_eq!(actual, expected);

        // Verify non-<li> element children inside <ol> still advance the element index
        // identically to parent.element_children().iter().position(...).
        let mixed_doc = dom_query::Document::from(
            "<div id=\"root\"><ol start=\"10\"><!-- c --><li>First</li><span>mid</span><li>Second</li></ol></div>",
        );
        let mixed_md = html_fragment_to_markdown(&mixed_doc.select("#root").nodes()[0]);
        assert!(mixed_md.contains("10.  First"), "got: {mixed_md:?}");
        assert!(mixed_md.contains("12.  Second"), "got: {mixed_md:?}");
    }
    #[test]
    fn html_fragment_to_markdown_parity_nested_lists_blockquotes_code_blocks() {
        let html = concat!(
            "<div id=\"root\">",
            "<p></p><p>   \n\n  </p>",
            "<h2>Section</h2>",
            "<blockquote><p>Quoted <em>line</em> one.</p><p>Quoted <strong>line</strong> two.</p></blockquote>",
            "<ol start=\"3\">",
            "  <!-- leading comment -->",
            "  <li>Outer item 1<ul><li>Nested bullet A</li><li>Nested bullet B</li></ul></li>",
            "  <li>Outer item 2<ol start=\"7\"><li>Deep <code>inline `code`</code></li><li>Deep two</li></ol></li>",
            "</ol>",
            "<pre><code class=\"language-rust\">fn main() {\n    println!(\"hi\");\n}\n</code></pre>",
            "<p>After   \n\n\n   code.</p>",
            "</div>",
        );
        let doc = dom_query::Document::from(html);
        let root = doc.select("#root").nodes()[0];
        let actual = html_fragment_to_markdown(&root);

        let expected = concat!(
            "## Section\n\n",
            "> Quoted *line* one.\n",
            "> \n",
            "> Quoted **line** two.\n\n",
            "3.  Outer item 1\n",
            "    -   Nested bullet A\n",
            "    -   Nested bullet B\n",
            "4.  Outer item 2\n",
            "    7.  Deep `` inline `code` ``\n",
            "    8.  Deep two\n\n",
            "```rust\n",
            "fn main() {\n",
            "    println!(\"hi\");\n",
            "}\n",
            "```\n\n",
            "After code.",
        );
        assert_eq!(actual, expected);
    }
    #[test]
    #[ignore = "release performance benchmark"]
    fn bench_html_fragment_to_markdown_e2e() {
        use std::fmt::Write as _;
        use std::hint::black_box;
        use std::time::Instant;

        fn build_paragraphs(count: usize) -> String {
            let mut html = String::with_capacity(count * 72 + 32);
            html.push_str("<div id=\"root\">");
            for i in 0..count {
                let _ = write!(
                    html,
                    "<p>Paragraph {i} with sample body text for markdown conversion.</p>"
                );
            }
            html.push_str("</div>");
            html
        }

        fn build_ordered_list(count: usize) -> String {
            let mut html = String::with_capacity(count * 48 + 48);
            html.push_str("<div id=\"root\"><ol start=\"1\">");
            for i in 0..count {
                let _ = write!(html, "<li>Ordered list item {i} content.</li>");
            }
            html.push_str("</ol></div>");
            html
        }

        let cases: [(&str, String, usize); 4] = [
            ("200 <p>", build_paragraphs(200), 10),
            ("2,000 <p>", build_paragraphs(2_000), 3),
            ("10,000 <p>", build_paragraphs(10_000), 3),
            ("5,000 <ol><li>", build_ordered_list(5_000), 3),
        ];

        for (label, html, iters) in cases {
            let doc = dom_query::Document::from(html.as_str());
            let root = doc.select("#root").nodes()[0];
            let warmup = html_fragment_to_markdown(&root);
            let out_len = black_box(warmup.len());
            let mut samples_ms = Vec::with_capacity(iters);
            for _ in 0..iters {
                let start = Instant::now();
                let md = html_fragment_to_markdown(&root);
                let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                black_box(md.len());
                samples_ms.push(elapsed_ms);
            }
            samples_ms.sort_by(f64::total_cmp);
            let median_ms = samples_ms[samples_ms.len() / 2];
            eprintln!(
                "BENCH {label}: median={median_ms:.3} ms (samples={samples_ms:.3?}, out_bytes={out_len})"
            );
        }
    }
}
