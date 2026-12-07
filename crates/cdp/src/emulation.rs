//! What Playwright 1.64 sets on every new page of a context: user-agent metadata computed from
//! the agent string, default font families of the browser's platform, emulated media.

use serde_json::{Value, json};

/// The browser's platform as Playwright reads it from the default user agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Win,
    Mac,
    Linux,
}

impl Platform {
    /// `_platform()`: `Windows` in the agent is `win`, `Macintosh` is `mac`, the rest `linux`.
    pub fn of_user_agent(agent: &str) -> Self {
        if agent.contains("Windows") {
            Platform::Win
        } else if agent.contains("Macintosh") {
            Platform::Mac
        } else {
            Platform::Linux
        }
    }

    /// `platformToFontFamilies[platform]`, the parameters of `Page.setFontFamilies`.
    pub fn font_families(self) -> Value {
        let text = match self {
            Platform::Linux => FONTS_LINUX,
            Platform::Mac => FONTS_MAC,
            Platform::Win => FONTS_WIN,
        };
        // INFALLIBLE: the tables are constant JSON copied from the driver.
        serde_json::from_str(text).unwrap_or(Value::Null)
    }
}

const FONTS_LINUX: &str = r#"{"fontFamilies":{"standard":"Times New Roman","fixed":"Monospace","serif":"Times New Roman","sansSerif":"Arial","cursive":"Comic Sans MS","fantasy":"Impact"}}"#;
const FONTS_MAC: &str = r#"{"fontFamilies":{"standard":"Times","fixed":"Courier","serif":"Times","sansSerif":"Helvetica","cursive":"Apple Chancery","fantasy":"Papyrus"},"forScripts":[{"script":"jpan","fontFamilies":{"standard":"Hiragino Kaku Gothic ProN","fixed":"Osaka-Mono","serif":"Hiragino Mincho ProN","sansSerif":"Hiragino Kaku Gothic ProN"}},{"script":"hang","fontFamilies":{"standard":"Apple SD Gothic Neo","serif":"AppleMyungjo","sansSerif":"Apple SD Gothic Neo"}},{"script":"hans","fontFamilies":{"standard":",PingFang SC,STHeiti","serif":"Songti SC","sansSerif":",PingFang SC,STHeiti","cursive":"Kaiti SC"}},{"script":"hant","fontFamilies":{"standard":",PingFang TC,Heiti TC","serif":"Songti TC","sansSerif":",PingFang TC,Heiti TC","cursive":"Kaiti TC"}}]}"#;
const FONTS_WIN: &str = r#"{"fontFamilies":{"standard":"Times New Roman","fixed":"Consolas","serif":"Times New Roman","sansSerif":"Arial","cursive":"Comic Sans MS","fantasy":"Impact"},"forScripts":[{"script":"cyrl","fontFamilies":{"standard":"Times New Roman","fixed":"Courier New","serif":"Times New Roman","sansSerif":"Arial"}},{"script":"arab","fontFamilies":{"fixed":"Courier New","sansSerif":"Segoe UI"}},{"script":"grek","fontFamilies":{"standard":"Times New Roman","fixed":"Courier New","serif":"Times New Roman","sansSerif":"Arial"}},{"script":"jpan","fontFamilies":{"standard":",Meiryo,Yu Gothic","fixed":"MS Gothic","serif":",Yu Mincho,MS PMincho","sansSerif":",Meiryo,Yu Gothic"}},{"script":"hang","fontFamilies":{"standard":"Malgun Gothic","fixed":"Gulimche","serif":"Batang","sansSerif":"Malgun Gothic","cursive":"Gungsuh"}},{"script":"hans","fontFamilies":{"standard":"Microsoft YaHei","fixed":"NSimsun","serif":"Simsun","sansSerif":"Microsoft YaHei","cursive":"KaiTi"}},{"script":"hant","fontFamilies":{"standard":"Microsoft JhengHei","fixed":"MingLiU","serif":"PMingLiU","sansSerif":"Microsoft JhengHei","cursive":"DFKai-SB"}}]}"#;

/// The parameters of `Emulation.setEmulatedMedia` for a context without media options.
pub fn emulated_media() -> Value {
    json!({"media": "", "features": [
        {"name": "prefers-color-scheme", "value": "light"},
        {"name": "prefers-reduced-motion", "value": "no-preference"},
        {"name": "forced-colors", "value": "none"},
        {"name": "prefers-contrast", "value": "no-preference"},
    ]})
}

/// The ASCII digits at the start of `s`.
fn digits(s: &str) -> &str {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    &s[..end]
}

/// `\d+(SEP\d+)?(SEP\d+)?` (`groups` parts at most) at the start of `s`, or `None`.
fn version(s: &str, sep: char, groups: usize) -> Option<&str> {
    let first = digits(s);
    if first.is_empty() {
        return None;
    }
    let mut end = first.len();
    for _ in 1..groups {
        let rest = &s[end..];
        let Some(after) = rest.strip_prefix(sep) else {
            break;
        };
        let more = digits(after);
        if more.is_empty() {
            break;
        }
        end += 1 + more.len();
    }
    Some(&s[..end])
}

/// The first match of `<prefix>VERSION` in `ua`.
fn after(ua: &str, prefix: &str, sep: char, groups: usize) -> Option<String> {
    ua.match_indices(prefix)
        .find_map(|(i, _)| version(&ua[i + prefix.len()..], sep, groups))
        .map(str::to_string)
}

/// `/Windows\D+(\d+(\.\d+)?(\.\d+)?)/`.
fn windows(ua: &str) -> Option<String> {
    ua.match_indices("Windows").find_map(|(i, _)| {
        let rest = &ua[i + "Windows".len()..];
        let skip = rest.find(|c: char| c.is_ascii_digit())?;
        (skip > 0).then(|| version(&rest[skip..], '.', 3).map(str::to_string))?
    })
}

/// `calculateUserAgentMetadata({userAgent, isMobile: false})`: the client hints Chromium sends
/// for an overridden agent, computed from the agent string.
pub fn user_agent_metadata(ua: &str) -> Value {
    let (mut platform, mut platform_version, mut arch) = ("Windows", String::new(), "x86");
    if let Some(v) = after(ua, "Android ", '.', 3) {
        (platform, platform_version, arch) = ("Android", v, "arm");
    } else if let Some(v) = after(ua, "iPhone OS ", '_', 2) {
        (platform, platform_version, arch) = ("iOS", v, "arm");
    } else if let Some(v) = after(ua, "iPad; CPU OS ", '_', 2) {
        (platform, platform_version, arch) = ("iOS", v, "arm");
    } else if let Some(v) = after(ua, "Mac OS X ", '_', 3) {
        (platform, platform_version) = ("macOS", v);
        if !ua.contains("Intel") {
            arch = "arm";
        }
    } else if let Some(v) = windows(ua) {
        (platform, platform_version) = ("Windows", v);
    } else if ua.to_lowercase().contains("linux") {
        platform = "Linux";
    }
    if ua.contains("ARM") {
        arch = "arm";
    }
    json!({
        "mobile": false,
        "model": "",
        "architecture": arch,
        "platform": platform,
        "platformVersion": platform_version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata() {
        let m = user_agent_metadata(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/156.0.0.0 Safari/537.36",
        );
        assert_eq!(
            m.to_string(),
            r#"{"mobile":false,"model":"","architecture":"x86","platform":"Windows","platformVersion":"10.0"}"#
        );
        let m = user_agent_metadata("X (X11; Linux aarch64) ARM");
        assert_eq!(
            (m["platform"].as_str(), m["architecture"].as_str()),
            (Some("Linux"), Some("arm"))
        );
        let m = user_agent_metadata("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)");
        assert_eq!(m["platformVersion"], "10_15_7");
        assert_eq!(m["architecture"], "x86");
        assert_eq!(user_agent_metadata("Windows")["platformVersion"], "");
        assert_eq!(
            Platform::Win.font_families()["fontFamilies"]["fixed"],
            "Consolas"
        );
    }
}
