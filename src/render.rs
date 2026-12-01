//! Self-contained interactive HTML flame graph.

use crate::profile::Profile;
use serde::Serialize;

const TEMPLATE: &str = include_str!("template.html");

#[derive(Serialize, Default, Debug)]
pub struct Meta {
    pub unit: Option<&'static str>,
    pub mode: Option<crate::Mode>,
    pub sample_interval: Option<f64>,
    pub hz: Option<u32>,
    pub secs: Option<f64>,
    pub threads: Option<usize>,
    pub paused_pct: Option<f64>,
}

#[derive(Serialize)]
struct Payload<'a> {
    title: &'a str,
    meta: &'a Meta,
    tree: crate::profile::Node,
    hot: Vec<crate::profile::Hot>,
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `min_frac`: drop branches smaller than this fraction of all samples (0.0 keeps everything).
pub fn html(profile: &Profile, title: &str, meta: &Meta, min_frac: f64) -> String {
    let payload = Payload {
        title,
        meta,
        tree: profile.tree(min_frac, meta.mode),
        hot: profile.hot().into_iter().take(60).collect(),
    };
    let json = serde_json::to_string(&payload).expect("profile is always serializable");
    // Function names are untrusted. Escaping every '<' (valid in both JSON and JS strings)
    // rules out "</script>" and the "<!--<script>" double-escape state in one go.
    let json = json.replace('<', "\\u003c");
    TEMPLATE
        .replace("__TITLE__", &escape_html(title))
        .replace("__DATA__", &json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_safe_and_embeds_data() {
        let mut p = Profile::default();
        p.add("main;</script><b>x 5", 1); // hostile frame name
        let out = html(&p, "<img src=x>", &Meta::default(), 0.0);
        assert!(!out.contains("<img src=x>"));
        assert!(out.contains("&lt;img src=x&gt;"));
        assert_eq!(
            out.matches("</script>").count(),
            1,
            "only the template's own closing tag"
        );
        assert!(out.contains("\"n\":\"all\""));
        assert!(!out.contains("__DATA__") && !out.contains("__TITLE__"));
    }
}
