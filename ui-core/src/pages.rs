//! 页面装配。

mod push;
mod saves;
mod settings;
mod stats;

use super::glass;
use super::node::Node;
use super::snapshot::{Page, Snapshot};

/// 按当前页装配整棵树（含外壳）。
pub fn render(snapshot: &Snapshot) -> Node {
    if !snapshot.native_ui {
        let mut landing = Node::new(super::node::Tag::Div)
            .full()
            .column()
            .gap(super::theme::GAP_LG)
            .pad_y(super::theme::PAGE_PAD_Y)
            .child(glass::top_bar(snapshot));
        if !snapshot.status.is_empty() {
            landing = landing.child(super::node::label(
                &snapshot.status,
                super::theme::SIZE_SMALL,
                snapshot.status_kind.color(),
            ));
        }
        landing = landing.child(glass::primary_button(
            if snapshot.panel_probe_pending {
                "正在探测手环…"
            } else {
                "打开控制面板"
            },
            super::actions::OPEN_PANEL,
            !snapshot.panel_probe_pending,
            snapshot,
        ));
        if snapshot.probe_send_failed {
            landing = landing.child(glass::ghost_button(
                "仍然打开",
                super::actions::OPEN_PANEL_ANYWAY,
                true,
                snapshot,
            ));
        }
        return landing
            .child(glass::note("如果打不开控制面板，再使用原生页面"))
            .child(glass::ghost_button(
                "改用原生界面",
                super::actions::USE_NATIVE,
                true,
                snapshot,
            ));
    }
    let content = match snapshot.page {
        Page::Push => push::render(snapshot),
        Page::Saves => saves::render(snapshot),
        Page::Stats => stats::render(snapshot),
        Page::Settings => settings::render(snapshot),
    };
    glass::shell(snapshot, content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::{self, Action};

    #[test]
    fn landing_explains_native_page_is_the_fallback() {
        let landing = render(&Snapshot::default());
        let texts = landing.texts();
        let hint = texts
            .iter()
            .position(|text| *text == "如果打不开控制面板，再使用原生页面")
            .expect("原生页面入口旁要有降级提示");
        let open = texts
            .iter()
            .position(|text| *text == "打开控制面板")
            .expect("要有控制面板入口");
        let native = texts
            .iter()
            .position(|text| *text == "改用原生界面")
            .expect("要有原生页面入口");
        assert!(
            open < hint && hint < native,
            "提示应位于两个入口之间：{texts:?}"
        );
    }

    #[test]
    fn landing_shows_errors_and_keeps_retry_and_native_actions() {
        let mut snapshot = Snapshot::default();
        snapshot.status_kind = crate::StatusKind::Bad;
        for message in [
            "控制面板服务尚未启动或启动失败，请稍后重试；若仍失败请重启插件或改用原生界面",
            "打开控制面板失败，请检查浏览器权限后重试，或改用原生界面",
        ] {
            snapshot.status = message.into();
            let tree = render(&snapshot);
            assert!(tree.texts().contains(&message));
            for action in [actions::OPEN_PANEL, actions::USE_NATIVE] {
                assert_eq!(
                    tree.find(|node| node.get("on.click") == Some(action)).len(),
                    1
                );
            }
        }
    }

    #[test]
    fn landing_shows_still_open_button_after_probe_send_failure() {
        let mut snapshot = Snapshot::default();
        assert!(!render(&snapshot).texts().contains(&"仍然打开"));
        snapshot.panel_probe_pending = true;
        let waiting = render(&snapshot);
        assert!(waiting.texts().contains(&"正在探测手环…"));
        assert!(
            waiting
                .find(|node| node.get("on.click") == Some(actions::OPEN_PANEL))
                .is_empty()
        );
        assert!(!waiting.texts().contains(&"仍然打开"));

        snapshot.panel_probe_pending = false;
        snapshot.probe_send_failed = true;
        let landing = render(&snapshot);
        assert!(landing.texts().contains(&"仍然打开"));
        assert_eq!(
            landing
                .find(|node| node.get("on.click") == Some(actions::OPEN_PANEL_ANYWAY))
                .len(),
            1
        );
        assert_eq!(
            actions::parse(actions::OPEN_PANEL_ANYWAY),
            Some(Action::OpenPanelAnyway)
        );
    }

    #[test]
    fn landing_and_native_entry_are_reachable() {
        let mut snapshot = Snapshot::default();
        let landing = render(&snapshot);
        for (id, text, action) in [
            (actions::OPEN_PANEL, "打开控制面板", Action::OpenPanel),
            (actions::USE_NATIVE, "改用原生界面", Action::UseNative),
        ] {
            assert_eq!(
                landing.find(|node| node.get("on.click") == Some(id)).len(),
                1
            );
            assert!(landing.texts().contains(&text));
            assert_eq!(actions::parse(id), Some(action));
        }
        assert!(
            landing
                .find(|node| node.get("on.click") == Some(actions::CONNECT))
                .is_empty()
        );
        snapshot.native_ui = true;
        for page in Page::ALL {
            snapshot.page = page;
            let native = render(&snapshot);
            assert_eq!(
                native
                    .find(|node| node.get("on.click") == Some(actions::BACK_TO_LANDING))
                    .len(),
                1
            );
            assert!(native.texts().contains(&"返回主界面"));
            assert!(
                native
                    .find(|node| node.get("on.click") == Some(actions::OPEN_PANEL))
                    .is_empty()
            );
        }
        assert_eq!(
            actions::parse(actions::BACK_TO_LANDING),
            Some(Action::BackToLanding)
        );
    }
}
