//! Draws the common Mermaid diagrams (flowcharts and sequence diagrams) as SVG, without external
//! libraries. Anything else gives None and is shown as its source.

use std::collections::HashMap;
use std::fmt::Write;

/// Most nodes, participants or lines of a diagram that is drawn.
const MAX: usize = 200;

pub fn to_svg(source: &str) -> Option<String> {
    let lines: Vec<&str> = source
        .lines()
        .flat_map(|l| l.split(';'))
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("%%"))
        .collect();
    if lines.len() > MAX * 2 {
        return None;
    }
    let mut head = lines.first()?.split_whitespace();
    match head.next()? {
        "graph" | "flowchart" => flowchart(head.next().unwrap_or("TD"), &lines[1..]),
        "sequenceDiagram" => sequence(&lines[1..]),
        _ => None,
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn label(text: &str) -> String {
    let text = text.trim().trim_matches('"').replace("<br/>", " ").replace("<br>", " ");
    escape(&text.chars().take(48).collect::<String>())
}

fn svg(width: usize, height: usize, body: &str) -> String {
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {width} {height}\" width=\"{width}\" \
         height=\"{height}\" font-family=\"sans-serif\" font-size=\"13\" style=\"background:#fff;max-width:100%;height:auto\">\
         <defs><marker id=\"a\" viewBox=\"0 0 10 10\" refX=\"9\" refY=\"5\" markerWidth=\"7\" markerHeight=\"7\" \
         orient=\"auto-start-reverse\"><path d=\"M0 0L10 5L0 10z\" fill=\"#444\"/></marker></defs>{body}</svg>"
    )
}

fn text(out: &mut String, x: usize, y: usize, what: &str) {
    let _ = write!(
        out,
        "<text x=\"{x}\" y=\"{y}\" text-anchor=\"middle\" dominant-baseline=\"middle\" fill=\"#111\">{what}</text>"
    );
}

/// A node reference such as `A`, `A[Label]` or `B{Choice}` at the start of `s`: its id, label and
/// what follows.
fn node(s: &str) -> Option<(&str, Option<&str>, &str)> {
    let s = s.trim_start();
    let end = s.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(s.len());
    let (id, rest) = s.split_at(end);
    if id.is_empty() {
        return None;
    }
    let Some(open) = rest.chars().next().filter(|c| matches!(c, '[' | '(' | '{')) else {
        return Some((id, None, rest));
    };
    let close = match open {
        '[' => ']',
        '(' => ')',
        _ => '}',
    };
    let mut depth = 0;
    for (at, c) in rest.char_indices() {
        depth += i32::from(c == open) - i32::from(c == close);
        if depth == 0 {
            let inner = rest[1..at].trim_matches(|c| matches!(c, '[' | ']' | '(' | ')' | '{' | '}' | '/' | '\\'));
            return Some((id, Some(inner), &rest[at + 1..]));
        }
    }
    None
}

/// A link at the start of `s`: its label and what follows.
fn link(s: &str) -> Option<(Option<&str>, &str)> {
    let s = s.trim_start();
    let arrow = |c: char| matches!(c, '-' | '=' | '.' | '>');
    if !s.starts_with("--") && !s.starts_with("-.") && !s.starts_with("==") {
        return None;
    }
    let end = s.find(|c: char| !arrow(c)).unwrap_or(s.len());
    let (first, rest) = s.split_at(end);
    if let Some(rest) = rest.trim_start().strip_prefix('|') {
        let (words, rest) = rest.split_once('|')?;
        return Some((Some(words), rest));
    }
    // `A -- words --> B`
    if !first.ends_with('>') && first.len() == 2 {
        let at = rest.find("-->").or_else(|| rest.find("==>")).or_else(|| rest.find(".->"))?;
        return Some((Some(&rest[..at]), &rest[at + 3..]));
    }
    Some((None, rest))
}

/// Depth-first from `at`, keeping the links that do not lead back to a node on the way there.
fn walk(at: usize, edges: &[(usize, usize, Option<&str>)], seen: &mut [u8], forward: &mut Vec<(usize, usize)>) {
    if seen[at] != 0 {
        return;
    }
    seen[at] = 1;
    for &(_, to, _) in edges.iter().filter(|e| e.0 == at) {
        if seen[to] != 1 {
            forward.push((at, to));
            walk(to, edges, seen, forward);
        }
    }
    seen[at] = 2;
}

fn flowchart(direction: &str, lines: &[&str]) -> Option<String> {
    let mut ids: HashMap<&str, usize> = HashMap::new();
    let mut labels: Vec<&str> = vec![];
    let mut edges: Vec<(usize, usize, Option<&str>)> = vec![];
    for line in lines {
        let word = line.split_whitespace().next().unwrap_or_default();
        if ["subgraph", "end", "style", "classDef", "class", "linkStyle", "click", "direction"].contains(&word) {
            continue;
        }
        let mut add = |id, text: Option<_>| {
            let at = *ids.entry(id).or_insert_with(|| {
                labels.push(id);
                labels.len() - 1
            });
            if let Some(t) = text {
                labels[at] = t;
            }
            at
        };
        let (id, words, mut rest) = node(line)?;
        let mut from = add(id, words);
        while let Some((edge, after)) = link(rest) {
            let (id, words, after) = node(after)?;
            let to = add(id, words);
            edges.push((from, to, edge));
            (from, rest) = (to, after);
        }
        if !rest.trim().is_empty() {
            return None;
        }
    }
    if labels.is_empty() || labels.len() > MAX || edges.len() > MAX * 2 {
        return None;
    }
    // Each node goes one rank after the furthest of those leading to it, links back aside.
    let mut forward = vec![];
    let mut seen = vec![0; labels.len()];
    for n in 0..labels.len() {
        walk(n, &edges, &mut seen, &mut forward);
    }
    let mut rank = vec![0; labels.len()];
    for _ in 0..labels.len() {
        for &(a, b) in &forward {
            rank[b] = rank[b].max(rank[a] + 1);
        }
    }
    let across = matches!(direction, "LR" | "RL");
    let mut used = vec![0; labels.len()];
    let (w, h) = (160, 40);
    let (step_x, step_y) = if across { (240, 70) } else { (190, 110) };
    let at: Vec<(usize, usize)> = rank
        .iter()
        .map(|&r| {
            let n = used[r];
            used[r] += 1;
            let (col, row) = if across { (r, n) } else { (n, r) };
            (20 + col * step_x + w / 2, 20 + row * step_y + h / 2)
        })
        .collect();
    let mut out = String::new();
    for &(a, b, words) in &edges {
        let ((mut x1, mut y1), (mut x2, mut y2)) = (at[a], at[b]);
        // Links both ways run side by side.
        if edges.iter().any(|e| (e.0, e.1) == (b, a)) && a != b {
            let aside = |v: usize| if forward.contains(&(a, b)) { v - 9 } else { v + 9 };
            if across {
                (y1, y2) = (aside(y1), aside(y2));
            } else {
                (x1, x2) = (aside(x1), aside(x2));
            }
        }
        // From the side of one box to the side of the other.
        let (start, end) = if across && x1 != x2 {
            let right = x2 > x1;
            ((if right { x1 + w / 2 } else { x1 - w / 2 }, y1), (if right { x2 - w / 2 } else { x2 + w / 2 }, y2))
        } else if y1 != y2 {
            let down = y2 > y1;
            ((x1, if down { y1 + h / 2 } else { y1 - h / 2 }), (x2, if down { y2 - h / 2 } else { y2 + h / 2 }))
        } else {
            ((x1, y1 + h / 2), (x2, y2 + h / 2))
        };
        let _ = write!(
            out,
            "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"#444\" marker-end=\"url(#a)\"/>",
            start.0, start.1, end.0, end.1
        );
        if let Some(words) = words {
            text(&mut out, (start.0 + end.0) / 2, (start.1 + end.1) / 2 - 6, &label(words));
        }
    }
    for (i, &(x, y)) in at.iter().enumerate() {
        let _ = write!(
            out,
            "<rect x=\"{}\" y=\"{}\" width=\"{w}\" height=\"{h}\" rx=\"6\" fill=\"#eef2ff\" stroke=\"#444\"/>",
            x - w / 2,
            y - h / 2
        );
        text(&mut out, x, y, &label(labels[i]));
    }
    let width = at.iter().map(|p| p.0).max()? + w / 2 + 20;
    let height = at.iter().map(|p| p.1).max()? + h / 2 + 30;
    Some(svg(width, height, &out))
}

fn sequence(lines: &[&str]) -> Option<String> {
    let mut names: Vec<(String, String)> = vec![];
    // (from, to, dashed, text); a note has no recipient.
    let mut steps: Vec<(usize, Option<usize>, bool, String)> = vec![];
    let find = |names: &mut Vec<(String, String)>, id: &str| {
        let id = id.trim().trim_start_matches(['+', '-']).trim();
        names.iter().position(|n| n.0 == id).unwrap_or_else(|| {
            names.push((id.to_string(), id.to_string()));
            names.len() - 1
        })
    };
    for line in lines {
        let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        if matches!(word, "participant" | "actor") {
            let (id, shown) = rest.split_once(" as ").unwrap_or((rest, rest));
            let at = find(&mut names, id);
            names[at].1 = shown.trim().to_string();
        } else if word.eq_ignore_ascii_case("note") {
            let (place, words) = rest.split_once(':')?;
            let who = place.split([' ', ',']).find(|w| !["over", "left", "right", "of", ""].contains(w))?;
            let at = find(&mut names, who);
            steps.push((at, None, false, words.to_string()));
        } else if let Some((arrow, words)) = line.split_once(':')
            && let Some(at) = arrow.find("->").or_else(|| arrow.find("-x")).or_else(|| arrow.find("-)"))
        {
            let dashed = arrow[..at].ends_with('-');
            let from = arrow[..at].trim_end_matches('-');
            let to = arrow[at + 2..].trim_start_matches(['>', ' ']);
            let (from, to) = (find(&mut names, from), find(&mut names, to));
            steps.push((from, Some(to), dashed, words.to_string()));
        }
        // Blocks (loop, alt, activate...) are left out.
    }
    if steps.is_empty() || names.len() > MAX / 4 {
        return None;
    }
    let x = |i: usize| 90 + i * 180;
    let bottom = 70 + steps.len() * 44;
    let mut out = String::new();
    for (i, (_, shown)) in names.iter().enumerate() {
        let _ = write!(
            out,
            "<line x1=\"{x}\" y1=\"50\" x2=\"{x}\" y2=\"{bottom}\" stroke=\"#999\" stroke-dasharray=\"4\"/>\
             <rect x=\"{}\" y=\"14\" width=\"150\" height=\"36\" rx=\"6\" fill=\"#eef2ff\" stroke=\"#444\"/>",
            x(i) - 75,
            x = x(i)
        );
        text(&mut out, x(i), 32, &label(shown));
    }
    for (n, (from, to, dashed, words)) in steps.iter().enumerate() {
        let y = 88 + n * 44;
        let a = x(*from);
        match to {
            Some(to) => {
                let dash = if *dashed { " stroke-dasharray=\"5\"" } else { "" };
                let b = x(*to);
                let path = if a == b { format!("M{a} {} h40 v16 h-40", y - 8) } else { format!("M{a} {y} H{b}") };
                let _ = write!(out, "<path d=\"{path}\" fill=\"none\" stroke=\"#444\"{dash} marker-end=\"url(#a)\"/>");
                text(&mut out, (a + b) / 2, y - 12, &label(words));
            }
            None => text(&mut out, a, y - 6, &format!("[{}]", label(words))),
        }
    }
    Some(svg(x(names.len() - 1) + 90, bottom + 14, &out))
}

#[cfg(test)]
mod tests {
    use super::to_svg;

    #[test]
    fn draws_flowcharts_and_sequences_and_escapes_their_text() {
        let flow = to_svg("flowchart LR\n A[Start] -->|yes| B{Done?} --> C\n B -- no --> A").unwrap();
        for part in ["<svg", ">Start<", ">Done?<", ">yes<", ">no<"] {
            assert!(flow.contains(part), "{part}: {flow}");
        }
        let seq = to_svg("sequenceDiagram\n participant a as Alice\n a->>Bob: <b>hi</b>\n Bob-->>a: ok").unwrap();
        assert!(seq.contains(">Alice<") && seq.contains("&lt;b&gt;hi") && !seq.contains("<b>"), "{seq}");
        for other in ["pie\n \"a\": 1", "graph TD\n ???", ""] {
            assert!(to_svg(other).is_none(), "{other}");
        }
    }
}
