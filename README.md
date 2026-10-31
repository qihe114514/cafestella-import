# 星光咖啡馆与死神之蝶导入插件

AstroBox 插件 `cafestella-import`，当前版本 **3.2.1**，负责章节图片推送、存档管理、阅读统计和可选云存档同步。插件与主仓分别维护 Git 历史；主仓有意忽略此目录，发布时两边都要提交。

## 内置内容

- `packs/p00.pack`…`p20.pack`：21 个资源包，含公共资源、各线路图片、事件 CG、SD 演出与成人向 CG。
- `packs/index.json`：包清单；界面按本作线路及 CG 分组筛选，不沿用其他作品的章节表。
- `packs/cloud-config.json`：云服务入口。默认 `server` 为空，云同步显示“尚未配置”，不会把账号或存档发送到其他项目的服务。
- 剧情正文、流程图和鉴赏目录由手环应用提供，插件只推送图片并管理同步通道。

先同步公共资源，再按线路与需要同步其余资源；空间不足时可暂不传成人向 CG。插件删除资源包后可重新推送，存档删除仍需二次确认。

## 传输与界面

四页导航：推送、存档、统计、设置。保留原有设备条、常驻传输任务条与实色卡片样式。

- 协议 v3：飞行窗口、累计确认、gap 补发、慢写 pause、完成后的 `pack.list` 核对。
- 正常模式：16 KB 默认分片，每 4 片确认，优先稳定。
- 激进模式：32 KB 分片与更稀的确认，减少消息数；丢片需重发整窗，只在新手环能力协商允许时启用。
- 传片中禁止修改模式；断点按已写字节游标与文件路径恢复，不按旧分片下标猜测。
- 手环公共资源 `chapterNumber = 0` 合法，不启用其他作品的旧代版本闸门。

## 存档与可选云同步

本地存档功能不依赖网络：自动/手动槽查看、读档、删除、剪贴板导入导出都可用。

云功能按《甜蜜女友》近期方案适配：AstroBox 公开账号、QQ 一次性绑定、设备凭证、稳定 ID 三方合并、删除标记、冲突副本、写回后重新读取核对。`save-revision` 防止旧云快照覆盖手环新进度；云同步失败不影响本地游戏与章节推送。

启用前必须：

1. 在主仓配置并启动独立云服务（见 `docs/账号与云存档.md`），完成 HTTPS 反向代理和 NapCat 群配置。
2. 将本作 HTTPS 地址填入 `packs/cloud-config.json` 的 `server`，重新构建 ABP。
3. 在 AstroBox 登录后，从插件存档页生成绑定码，到允许的 QQ 群发送完整命令。
4. 验收双设备修改、离线删除、写回中断和手环新存档并发；未做这些验收前不能宣称云端已生产可用。

AstroBox 公开账号 ID 不是密码学身份证明，本功能只用于普通游戏存档，不用于敏感数据。凭证不得写日志。

## 构建与检查

本机 Windows 无 MSVC 链接器，Rust 宿主测试用 GNU 工具链；含中文的项目路径需复制到纯 ASCII 暂存目录。`@aiot-toolkit/jsc` 与 MinGW `dlltool` 仅属构建依赖，不进入业务代码。

```sh
# 在 ASCII 暂存目录中执行（路径按实际暂存位置调整）
RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-gnu cargo fmt --all
RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-gnu cargo test --workspace --target x86_64-pc-windows-gnu
RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-gnu cargo build --release --target wasm32-wasip2

# 将新 wasm 与 Cargo.lock 同步回插件目录后，从主仓运行：
node tools/run-python.js astrobox-plugin/cafestella-import/scripts/build_dist.py --release --skip-build --package
```

本轮验证：宿主逻辑 50 项、UI 107 项通过；1 项手工预览导出未执行。wasm 编译成功，ABP 含新 `cafestella_import.wasm`、API Level 4 / WASI 3 manifest 与全部 23 个附加文件。打包后须核对 wasm 哈希与 manifest，不要误用旧 dist 产物。

## 宿主接口与限制

`astrobox-ng-wit 0.4.0`，API Level 4 / WASI 3；UI 使用 `psys_host_v4::ui`，网络使用 `wstd`，设备/互联/第三方应用/账号/网络权限均在 manifest 声明。云配置缺失是显式状态，不会静默回退到其他游戏的服务。

尚未执行真实 AstroBox 账号读取、NapCat 上报、HTTPS 反代、真机蓝牙传输与触控、双设备云同步验收。测试中的本作存档夹具是协议合成样本，不冒充真机抓包。
