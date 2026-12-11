//! 频道声明落地：把配置里的 ChannelSpec 映射成可用的本地频道。
//!
//! 更新子菜单与启动自检共用这里的「落地目录 / 本地声明 / 形态守卫 / 本地版本标记」，
//! 保证「自检说有更新、点进去却拒绝更新」不会发生。

use std::fs;
use std::path::{Path, PathBuf};

use umaai_update::{Channel, CheckOutcome};

use crate::config::{ChannelDest, ChannelGuard, ChannelSpec, LauncherConfig};
use crate::ui::{Result, fail};

/// 频道在安装根下的落地目录
pub(super) fn dest_dir(spec: &ChannelSpec, config: &LauncherConfig, install: &Path) -> PathBuf {
    match spec.dest {
        ChannelDest::Data => install.join(config.layout.data_dir),
        ChannelDest::Portable => install.join(config.layout.portable_dir),
    }
}

/// 频道目录是否在位；不在位时不参与自检，避免「目录缺失 = 全部待更新」的假警报
pub(super) fn ready(spec: &ChannelSpec, config: &LauncherConfig, install: &Path) -> bool {
    dest_dir(spec, config, install).is_dir()
}

/// 声明本地频道；schema 门控时读本地清单并绑定 schema 版本
pub(super) fn declare(spec: &ChannelSpec, config: &LauncherConfig, install: &Path) -> Result<Channel> {
    let channel = Channel::data(spec.id, spec.label, dest_dir(spec, config, install))?;
    if !spec.schema_gated {
        return Ok(channel);
    }
    Ok(channel.expect_schema(data_schema(install, config.schema_manifest)?))
}

/// 读本地数据清单的 schema 版本（清单路径相对安装根）
fn data_schema(install: &Path, manifest_rel: &str) -> Result<u32> {
    let path = install.join(manifest_rel);
    let text = fs::read_to_string(&path).map_err(|err| fail(format!("读取 {} 失败：{err}", path.display())))?;
    let parsed: SchemaManifest =
        serde_json::from_str(&text).map_err(|err| fail(format!("解析 {} 失败：{err}", path.display())))?;
    Ok(parsed.schema_version)
}

/// 本地清单里本模块关心的字段
#[derive(serde::Deserialize)]
struct SchemaManifest {
    /// 数据 schema 版本
    schema_version: u32,
}

/// 本地版本标记（已经是最新时优先显示它，离线也读得到）
pub(super) fn local_version(spec: &ChannelSpec, config: &LauncherConfig, install: &Path) -> Option<String> {
    let name = spec.local_version?;
    let text = fs::read_to_string(dest_dir(spec, config, install).join(name)).ok()?;
    /// 版本标记里本模块关心的字段
    #[derive(serde::Deserialize)]
    struct Local {
        /// 已安装版本
        version: String,
    }
    serde_json::from_str::<Local>(&text).ok().map(|local| local.version)
}

/// 文件形态守卫：拒绝任何本仓不接受的路径
pub(super) fn guard(spec: &ChannelSpec, outcome: &CheckOutcome) -> Result<()> {
    match &spec.guard {
        ChannelGuard::ExactSet(wanted) => guard_exact(wanted, outcome),
        ChannelGuard::RootExt(ext) => guard_root_ext(ext, outcome),
        ChannelGuard::SubdirZip { dir, ext, root_files } => guard_subdir_zip(dir, ext, root_files, outcome),
    }
}

/// 白名单严格相等（排序后比较，忽略清单内的原始顺序）
fn guard_exact(wanted: &[&str], outcome: &CheckOutcome) -> Result<()> {
    let mut got: Vec<&str> = outcome.files.iter().map(|file| file.path.as_str()).collect();
    let mut want = wanted.to_vec();
    got.sort_unstable();
    want.sort_unstable();
    if got != want {
        return Err(fail(format!("清单与本地约定不一致，远端文件 {got:?}，只允许 {want:?}")));
    }
    Ok(())
}

/// 只接受落地目录根下的指定扩展名
fn guard_root_ext(ext: &str, outcome: &CheckOutcome) -> Result<()> {
    for file in &outcome.files {
        let path = file.path.as_str();
        if path.contains('/') || !path.ends_with(ext) {
            return Err(fail(format!("清单包含非 {ext} 根文件：{path}")));
        }
    }
    Ok(())
}

/// 只接受指定子目录下的单层文件（指定扩展名）加根目录白名单文件
fn guard_subdir_zip(dir: &str, ext: &str, root_files: &[&str], outcome: &CheckOutcome) -> Result<()> {
    let prefix = format!("{dir}/");
    for file in &outcome.files {
        let path = file.path.as_str();
        if root_files.contains(&path) {
            continue;
        }
        let ok = path.strip_prefix(&prefix).is_some_and(|rest| {
            !rest.starts_with('.') && rest.len() > ext.len() && !rest.contains('/') && rest.ends_with(ext)
        });
        if !ok {
            return Err(fail(format!(
                "清单包含非法条目：{path}（只允许 {dir}/*{ext} 与 {root_files:?}）"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testconfig::{MATSURI, ONSEN};
    use umaai_update::FileEntry;

    /// 构造一个指定文件集的检查结果
    fn outcome(paths: &[&str]) -> CheckOutcome {
        CheckOutcome {
            version: "v1".to_string(),
            files: paths
                .iter()
                .map(|path| FileEntry {
                    path: (*path).to_string(),
                    size: 1,
                    sha256: "0".repeat(64),
                })
                .collect(),
            pending: Vec::new(),
            pending_bytes: 0,
        }
    }

    /// 频道 id 与显示名一一对应（菜单 / 远端目录 / 显示三处不许漂）
    #[test]
    fn spec_ids_and_labels() {
        let ids: Vec<&str> = MATSURI.channels.iter().map(|spec| spec.id).collect();
        assert_eq!(ids, ["ai_data", "ura_data", "ura_plugins"]);
        assert_eq!(MATSURI.channels[2].label, "小黑板插件");
        assert_eq!(MATSURI.channels[1].label, "小黑板数据");
    }

    /// 落地目录跟随频道声明（Data 落 data_dir，Portable 落 portable_dir）
    #[test]
    fn dest_follows_spec() {
        let install = Path::new("/app");
        assert_eq!(dest_dir(&MATSURI.channels[0], &MATSURI, install), install.join("data"));
        assert_eq!(
            dest_dir(&MATSURI.channels[1], &MATSURI, install),
            install.join(".portable")
        );
        assert_eq!(
            dest_dir(&ONSEN.channels[0], &ONSEN, install),
            install.join("onsen_data")
        );
    }

    /// 白名单严格相等：三张基础表通过，扩展或多出文件拒绝
    #[test]
    fn exact_set_guard_is_strict() {
        let spec = &MATSURI.channels[0];
        assert!(guard(spec, &outcome(&["umaDB.json", "cardDB.json", "text_data_dict.json"])).is_ok());
        assert!(guard(spec, &outcome(&["umaDB.json", "cardDB.json"])).is_err());
        assert!(
            guard(
                spec,
                &outcome(&["umaDB.json", "cardDB.json", "text_data_dict.json", "events.json"])
            )
            .is_err()
        );
        assert!(guard(spec, &outcome(&["ai_data/umaDB.json"])).is_err());
    }

    /// 根扩展名频道只接受根目录该扩展名
    #[test]
    fn root_ext_guard_rejects_subdir_and_other_ext() {
        let spec = &MATSURI.channels[1];
        assert!(guard(spec, &outcome(&["events_male.br", "names.br"])).is_ok());
        assert!(guard(spec, &outcome(&["config.yaml"])).is_err());
        assert!(guard(spec, &outcome(&["sub/events.br"])).is_err());
    }

    /// 子目录压缩包频道：只接受 Plugins 下的单层 zip 与根白名单文件
    #[test]
    fn subdir_zip_guard_scope() {
        let spec = &MATSURI.channels[2];
        assert!(
            guard(
                spec,
                &outcome(&[
                    "version.json",
                    "Plugins/SendGameStatusPlugin.zip",
                    "Plugins/SkillTipsResponseAnalyzer.zip"
                ])
            )
            .is_ok()
        );
        for bad in [
            "Plugins/PluginData/game1.json",
            "PluginData/SendGameStatusPlugin/thisTurn.json",
            "Plugins/sub/deep.zip",
            "Plugins/readme.txt",
            "names.br",
            "Plugins/.zip",
            "Plugins\\DMMPlugin.zip",
            "Plugins/../version.json",
        ] {
            assert!(guard(spec, &outcome(&[bad])).is_err(), "{bad} 应被拒绝");
        }
    }

    /// 第二套虚构配置（onsen）走同一套守卫：扩展名不同也照常工作
    #[test]
    fn second_config_guard() {
        let exact = &ONSEN.channels[0];
        assert!(guard(exact, &outcome(&["hotelDB.json", "text_data.json"])).is_ok());
        assert!(guard(exact, &outcome(&["hotelDB.json"])).is_err());
        let ext = &ONSEN.channels[1];
        assert!(guard(ext, &outcome(&["pack.bin"])).is_ok());
        assert!(guard(ext, &outcome(&["pack.zip"])).is_err());
    }
}
