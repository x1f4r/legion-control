//! Notifications of the Windows desktop.

/// Shows a notification from the app whose Start menu shortcut carries `app_id`. Without such a
/// shortcut, as for a build that was never installed, Windows shows nothing.
#[cfg(all(windows, feature = "desktop-shell"))]
pub fn show(app_id: &str, title: &str, body: &str) -> std::result::Result<(), String> {
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::core::HSTRING;

    let show = || -> windows::core::Result<()> {
        let content = XmlDocument::new()?;
        content.LoadXml(&HSTRING::from(toast_xml(title, body)))?;
        let toast = ToastNotification::CreateToastNotification(&content)?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(app_id))?.Show(&toast)
    };
    show().map_err(|err| err.to_string())
}

/// The notification as Windows reads it. File and machine names come from elsewhere, so they are
/// escaped and lose what XML cannot carry.
#[cfg(any(all(windows, feature = "desktop-shell"), test))]
fn toast_xml(title: &str, body: &str) -> String {
    fn text(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        for c in raw.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                c if c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}') => out.push(' '),
                c => out.push(c),
            }
        }
        out
    }
    format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text>\
         </binding></visual></toast>",
        text(title),
        text(body)
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_cannot_add_to_the_notification() {
        let xml = super::toast_xml("a<b>&\u{1}", "</text><image src='x'/>");
        assert!(xml.contains("<text>a&lt;b&gt;&amp; </text>"), "{xml}");
        assert!(!xml.contains("<image"), "{xml}");
    }
}
