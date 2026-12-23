//! `java-analyzer/findUsages` 的 `scope: "all"`：依赖库里的类对符号的引用。
//!
//! 数据库只有载入过的文件，依赖库的源码平时只在用户打开时才进来。搜索依赖库符号的用法时，
//! 先在类路径上找出可能引用它的库类（class 文件的常量池里同时有成员名和声明它的类型的名字），
//! 物化成源码或反编译的桩文件，由主循环临时载入数据库，搜完再卸掉。
//! 文件不经过编辑器的 `didOpen` / `didClose`，所以不会产生诊断，也不算用户的编辑。
//!
//! 局限：被编译器内联的常量（`static final` 的基本类型和字符串）在 class 文件里不留引用；
//! JDK 自己的类不搜（体量太大，几乎都是噪音）。

use std::{collections::BTreeMap, path::PathBuf};

use rayon::prelude::*;
use rustc_hash::FxHashSet;

use crate::{global_state::Snapshot, handlers, lsp_ext::FindUsagesParams};

/// 一次搜索最多载入的库类（按最外层类算）：再多就搜不动了，结果标为不完整。
const MAX_CLASSES: usize = 2000;
/// 超过这个大小的 class 文件不扫描。
const MAX_CLASS_BYTES: usize = 8 << 20;

/// 需要载入的库文件。
pub struct Plan {
    pub files: Vec<PathBuf>,
    /// `false`：命中的库类太多，只载入了一部分。
    pub complete: bool,
}

/// 找出可能引用光标下符号的库类并物化。符号不在依赖库里时返回 `None`。
pub fn plan(snap: &Snapshot, params: &FindUsagesParams) -> anyhow::Result<Option<Plan>> {
    let (position, _) = handlers::position(
        snap,
        &lsp_types::TextDocumentPositionParams {
            text_document: params.text_document.clone(),
            position: params.position,
        },
    )?;
    let Some(target) = snap.analysis.library_target(position)? else {
        return Ok(None);
    };
    let class_paths = snap.analysis.class_paths()?;

    // 成员可以通过子类型的引用访问，所以声明它的类型和所有子类型都算
    let mut owners = vec![target.class.clone()];
    if target.member.is_some() {
        let mut seen: FxHashSet<String> = owners.iter().cloned().collect();
        let mut pending = owners.clone();
        while let Some(name) = pending.pop() {
            let subtypes = (0..class_paths.platform_count() as u32)
                .flat_map(|p| class_paths.view(p).direct_subtypes(&name));
            for subtype in subtypes {
                if seen.insert(subtype.name.to_string()) {
                    owners.push(subtype.name.to_string());
                    pending.push(subtype.name.to_string());
                }
            }
        }
    }
    let owners: Vec<Vec<u8>> = owners.into_iter().map(String::into_bytes).collect();
    let member = target.member.as_deref().map(str::as_bytes);

    // JDK 和目录（工作区模块的编译输出，源码已经在数据库里）不搜
    let searchable: Vec<bool> = (0..class_paths.container_count() as u32)
        .map(|idx| {
            !class_paths.is_jdk_container(idx)
                && class_paths
                    .container_path_at(idx)
                    .is_some_and(|path| path.is_file())
        })
        .collect();

    let found: Vec<(String, String, u32)> = (0..class_paths.platform_count() as u32)
        .into_par_iter()
        .flat_map(|platform| {
            class_paths
                .view(platform)
                .summaries()
                .par_iter()
                .map(move |summary| (platform, summary))
        })
        .filter_map(|(platform, summary)| {
            let class_path = class_paths.view(platform);
            let local = class_path.containers_of(&summary.name).next()?;
            let container = class_paths.global(platform, local);
            if !searchable.get(container as usize).copied().unwrap_or(false) {
                return None;
            }
            let bytes = class_path.read_class_bytes_from(local, &summary.name)?;
            if bytes.len() > MAX_CLASS_BYTES || !mentions(&bytes, &owners, member) {
                return None;
            }
            let outermost = summary.name.split('$').next().unwrap_or(&summary.name);
            Some((outermost.to_owned(), summary.name.to_string(), container))
        })
        .collect();
    // 一个源文件对应一个最外层类：内部类命中时载入的是外层类的文件
    let mut by_platform: BTreeMap<(bool, u32), BTreeMap<String, (String, u32)>> = BTreeMap::new();
    let own = snap.analysis.platform_index(position.file_id)?;
    for (outermost, name, container) in found {
        let platform = class_paths.locate(container).map_or(0, |(p, _)| p);
        // 光标所在的平台先挑：几个平台共用的 jar 只搜一次，在这个平台上搜
        by_platform
            .entry((platform != own, platform))
            .or_default()
            .entry(outermost)
            .or_insert((name, container));
    }
    let max_classes = MAX_CLASSES * by_platform.len().max(1);
    let mut seen = FxHashSet::default();
    let hits: Vec<(String, u32)> = by_platform
        .into_values()
        .flatten()
        .filter(|(outermost, (_, container))| {
            seen.insert((class_paths.library_of(*container), outermost.clone()))
        })
        .map(|(_, hit)| hit)
        .collect();

    let complete = hits.len() <= max_classes;
    let decompile = snap.config.user.decompiler.unwrap_or(true);
    // 数据库的快照不能跨线程共享：每个线程分一份自己的
    let todo: Vec<(String, u32)> = hits.into_iter().take(max_classes).collect();
    let threads = rayon::current_num_threads().max(1);
    let chunk_len = todo.len().div_ceil(threads).max(1);
    let chunks: Vec<(Vec<(String, u32)>, ide::Analysis)> = todo
        .chunks(chunk_len)
        .map(|chunk| (chunk.to_vec(), snap.analysis.clone()))
        .collect();
    let libraries = snap.libraries.clone();
    let materialized: Vec<anyhow::Result<Option<PathBuf>>> = chunks
        .into_par_iter()
        .flat_map_iter(|(chunk, analysis)| {
            let libraries = libraries.clone();
            chunk.into_iter().map(move |(name, container)| {
                libraries.materialize(&analysis, &name, Some(container), decompile)
            })
        })
        .collect();
    let mut files = Vec::with_capacity(materialized.len());
    for result in materialized {
        match result {
            Ok(Some(path)) => files.push(path),
            Ok(None) => {}
            // 被新的编辑取消：整个搜索作废
            Err(err) if err.is::<ide::Cancelled>() => return Err(err),
            Err(err) => tracing::warn!("无法载入库类来搜索用法: {err:#}"),
        }
    }
    files.sort();
    files.dedup();
    Ok(Some(Plan { files, complete }))
}

/// class 文件的常量池里是否同时有成员名（有的话）和某个声明类型的名字。
/// 常量池的字符串是原样存放的，直接在字节里找；偶尔的误判只会多载入一个文件。
fn mentions(bytes: &[u8], owners: &[Vec<u8>], member: Option<&[u8]>) -> bool {
    if let Some(member) = member {
        if memchr::memmem::find(bytes, member).is_none() {
            return false;
        }
    }
    owners
        .iter()
        .any(|owner| memchr::memmem::find(bytes, owner).is_some())
}

#[cfg(test)]
mod tests {
    use super::mentions;

    #[test]
    fn a_class_mentions_a_member_only_together_with_its_owner() {
        let bytes = b"\x01\x00\x08api/Same\x01\x00\x02id";
        let owners = vec![b"api/Same".to_vec()];
        assert!(mentions(bytes, &owners, Some(b"id")));
        assert!(mentions(bytes, &owners, None));
        assert!(!mentions(bytes, &owners, Some(b"other")));
        assert!(!mentions(bytes, &[b"api/Other".to_vec()], Some(b"id")));
    }
}
