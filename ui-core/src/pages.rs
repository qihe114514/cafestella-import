//! 页面装配。

pub(crate) mod landing;

use super::node::Node;
use super::snapshot::Snapshot;

/// 按当前状态装配整棵树：插件主面板只提供 HTML 控制面板入口。
pub fn render(snapshot: &Snapshot) -> Node {
    landing::render(snapshot)
}
