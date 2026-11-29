//! 插件主面板：只有一个打开 HTML 控制面板的入口。

use super::super::actions;
use super::super::node::{Node, Tag};
use super::super::snapshot::Snapshot;
use super::super::theme::*;

pub fn render(snapshot: &Snapshot) -> Node {
    let action = actions::OPEN_PANEL;
    let busy = snapshot.panel_preflight.is_some();
    let button = Node::text(Tag::Button, "打开控制面板")
        .size(HERO_FONT)
        .fg(BUTTON_PRIMARY_TEXT)
        .pad_x(HERO_PAD_X)
        .pad_y(HERO_PAD_Y)
        .radius(BUTTON_RADIUS)
        .shrink(0.0)
        .bg(if snapshot.is_pressed(action) {
            BUTTON_PRIMARY_PRESSED
        } else {
            BUTTON_PRIMARY
        })
        .h(HERO_HEIGHT)
        .full();
    let button = if busy {
        button.disabled().opacity(0.55)
    } else {
        button.click(action).press(&actions::press_id(action))
    };
    Node::new(Tag::Div)
        .full()
        .column()
        .gap(GAP_SM)
        .pad_x(PAGE_PAD_X)
        .pad_y(PAGE_PAD_Y)
        .child(button)
        .child_if(
            busy,
            Node::text(Tag::P, snapshot.panel_preflight.clone().unwrap_or_default())
                .full()
                .shrink(0.0)
                .size(TYPE_BODY)
                .fg(TEXT_MAIN),
        )
        .child_if(
            snapshot.panel_preflight_error.is_some(),
            Node::text(
                Tag::P,
                snapshot.panel_preflight_error.clone().unwrap_or_default(),
            )
            .full()
            .shrink(0.0)
            .size(TYPE_BODY)
            .fg(TEXT_MAIN),
        )
        .child_if(
            snapshot.panel_can_open_without_probe && !busy,
            Node::text(Tag::Button, "仍然打开控制面板")
                .full()
                .shrink(0.0)
                .size(BUTTON_FONT)
                .fg(BUTTON_GHOST_TEXT)
                .pad_x(BUTTON_PAD_X)
                .pad_y(BUTTON_PAD_Y)
                .radius(BUTTON_RADIUS)
                .bg(if snapshot.is_pressed(actions::OPEN_PANEL_ANYWAY) {
                    BUTTON_GHOST_PRESSED
                } else {
                    BUTTON_GHOST
                })
                .click(actions::OPEN_PANEL_ANYWAY)
                .press(&actions::press_id(actions::OPEN_PANEL_ANYWAY)),
        )
        .child_if(
            !busy && snapshot.transfer_recovery_hint,
            Node::text(Tag::P, crate::BAND_RECOVERY_HINT)
                .full()
                .shrink(0.0)
                .size(TYPE_BODY)
                .fg(TEXT_SUB),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::Page;

    fn base() -> Snapshot {
        let mut snapshot = Snapshot::default();
        snapshot.page = Page::Push;
        snapshot
    }

    #[test]
    fn plugin_panel_exposes_only_the_html_control_panel() {
        let tree = render(&base());
        let opens = tree.find(|node| node.get("on.click") == Some(actions::OPEN_PANEL));
        assert_eq!(opens.len(), 1);
        assert_eq!(tree.find(|node| node.get("on.click").is_some()).len(), 1);
        assert!(tree.texts().contains(&"打开控制面板"));
        assert!(!tree.texts().contains(&crate::BAND_RECOVERY_HINT));
    }

    #[test]
    fn missing_band_reply_shows_recovery_without_disabling_panel() {
        let mut snapshot = base();
        snapshot.transfer_recovery_hint = true;
        snapshot.panel_preflight_error = Some("3 秒内未收到手环回执".into());
        let tree = render(&snapshot);
        assert!(tree.texts().contains(&crate::BAND_RECOVERY_HINT));
        assert!(tree.texts().contains(&"3 秒内未收到手环回执"));
        assert_eq!(
            tree.find(|node| node.get("on.click") == Some(actions::OPEN_PANEL))
                .len(),
            1
        );
    }

    #[test]
    fn failed_probe_sending_exposes_explicit_open_anyway_action() {
        let mut snapshot = base();
        snapshot.panel_preflight_error = Some("未能向手环发送探测".into());
        snapshot.panel_can_open_without_probe = true;
        let tree = render(&snapshot);
        assert!(tree.texts().contains(&"仍然打开控制面板"));
        assert_eq!(
            tree.find(|node| node.get("on.click") == Some(actions::OPEN_PANEL_ANYWAY))
                .len(),
            1
        );
    }

    #[test]
    fn open_anyway_action_is_hidden_for_other_preflight_errors() {
        let mut snapshot = base();
        snapshot.panel_preflight_error =
            Some("未获得设备互联权限，请在 AstroBox 里允许后重试".into());
        let tree = render(&snapshot);
        assert!(!tree.texts().contains(&"仍然打开控制面板"));
    }

    #[test]
    fn preflight_shows_current_step_and_disables_extra_clicks() {
        let mut snapshot = base();
        let text = "3/4 正在申请设备互联权限并发送探测";
        snapshot.panel_preflight = Some(text.into());
        snapshot.transfer_recovery_hint = true;
        let tree = render(&snapshot);
        assert!(tree.texts().contains(&text));
        assert!(tree.find(|node| node.get("disabled") == Some("1")).len() == 1);
        assert!(tree.find(|node| node.get("on.click").is_some()).is_empty());
        assert!(!tree.texts().contains(&crate::BAND_RECOVERY_HINT));
    }

    #[test]
    fn open_panel_button_keeps_its_fixed_hero_dimensions() {
        let tree = render(&base());
        let button = tree
            .find(|node| node.get("on.click") == Some(actions::OPEN_PANEL))
            .pop()
            .expect("open panel button");
        assert_eq!(button.get("h"), Some(HERO_HEIGHT.to_string().as_str()));
        assert_eq!(button.get("size"), Some(HERO_FONT.to_string().as_str()));
        assert_eq!(button.get("w"), Some("full"));
        assert!(button.children.is_empty());
    }
}
