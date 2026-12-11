# 星光咖啡馆与死神之蝶导入插件

AstroBox 插件 `cafestella-import`，当前版本 **4.6.22**，负责补全资源包推送、存档管理、阅读统计和可选云存档同步。插件与主仓分别维护 Git 历史；主仓有意忽略此目录，发布时两边都要提交。

## 内置内容

- `packs/adult00.pack` 收录精选的 CG 补充图片，`packs/index.json` 是插件和阅读页共同使用的资源清单。
- `packs/index.json` 登记两个补全资源包。两包同步后可在阅读页点击「同步后重试」。
- `packs/cloud-config.json`：与《甜蜜女友》共用的云服务入口和 AstroBox/QQ 账号；存档使用 `/games/cafestella` 独立路由，与其他游戏槽位隔离。
- 章节文本随资源包传输；流程图和鉴赏目录由手环应用提供。插件按包内清单传输资源并管理同步通道。

安装后可按需推送补全图片及配套章节文本；流程图和鉴赏目录由手环应用提供。插件删除资源包后可重新推送，存档删除仍需二次确认。

## 传输与界面

打开控制面板前，插件会尝试向手环发送探测；没有在线手环或发送失败时，可以点「仍然打开」直接进入面板。

四页导航：推送、存档、统计、设置。保留原有设备条、常驻传输任务条与实色卡片样式；推送页不再显示旧章节路线筛选。

- 协议 v3：最多一片在途，写入后立即确认；保留 gap 补发、慢写 pause 和断点续传。
- 正常模式默认 16 KB；激进模式默认 32 KB，只在手环能力协商允许时启用。
- 插件直接从文件读包，仅为当前分片生成 Base64；全部发送后用新的 `pack.list` 回包核对安装，再开放同步。
- 传片中禁止修改模式；断点按已写字节游标与文件路径恢复，不按旧分片下标猜测。
- 手环公共资源 `chapterNumber = 0` 合法，不启用其他作品的旧代版本闸门。

## 存档与可选云同步

本地存档功能不依赖网络：自动/手动槽查看、读档、删除、剪贴板导入导出都可用。

云功能按《甜蜜女友》近期方案适配：AstroBox 公开账号、QQ 一次性绑定、设备凭证、稳定 ID 三方合并、删除标记、冲突副本、写回后重新读取核对。`save-revision` 防止旧云快照覆盖手环新进度；云同步失败不影响本地游戏与章节推送。

启用前必须：

1. 使用已配置的共享 HTTPS 云服务（见 `docs/账号与云存档.md`），服务端需支持 `cafestella` 游戏隔离协议。
2. 如需更换服务地址，编辑 `packs/cloud-config.json` 的 `server` 并重新构建 ABP。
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

发布时须核对 ABP 中的 WASM 与 release 构建产物哈希一致，且 manifest 声明的附加文件全部存在。

## 宿主接口与限制

`astrobox-ng-wit 0.4.0`，API Level 4 / WASI 3；UI 使用 `psys_host_v4::ui`，网络使用 `wstd`，设备/互联/第三方应用/账号/网络权限均在 manifest 声明。云配置缺失是显式状态，不会静默回退到其他游戏的服务。

尚未执行真实 AstroBox 账号读取、NapCat 上报、HTTPS 反代、真机蓝牙传输与触控、双设备云同步验收。测试中的本作存档夹具是协议合成样本，不冒充真机抓包。
