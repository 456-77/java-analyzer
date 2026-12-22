//! 服务器配置：来自 `initializationOptions` 和 `workspace/didChangeConfiguration`，
//! 以及从客户端能力里推导出来的开关。

use std::path::PathBuf;

use ide::{CompletionConfig, DiagnosticsConfig};
use lsp_types::{ClientCapabilities, PositionEncodingKind};
use project_model::LoadOptions;
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionEncoding {
    Utf8,
    Utf16,
}

/// 用户可以设置的选项。字段名即 JSON 里的键（camelCase）。
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct UserConfig {
    pub jdk_home: Option<PathBuf>,
    /// 构建文件没有声明编码的模块按这个编码读源码（比如 `"GBK"`）；已声明的仍优先，
    /// 合法的 UTF-8 仍按 UTF-8 读。相当于 IntelliJ 的 project encoding
    pub encoding: Option<String>,
    pub maven: MavenConfig,
    pub gradle: GradleConfig,
    pub completion: CompletionUserConfig,
    pub diagnostics: DiagnosticsUserConfig,
    pub code_lens: CodeLensUserConfig,
    /// 打开新建的空 `.java` 文件时填上 package 声明和同名的类；不设置时开启
    pub new_file_template: Option<bool>,
    /// 跳进没有源码的依赖库类时，在后台下载它的 sources jar；不设置时开启
    pub download_sources: Option<bool>,
    /// 没有源码的依赖库类生成桩代码时反编译方法体；不设置时开启
    pub decompiler: Option<bool>,
    /// 格式化的代码风格，键和 `.editorconfig` 里的相同（`indent_size`、`ij_java_brace_style`……），
    /// 值可以是字符串、数字或布尔值。覆盖编辑器传来的缩进设置，工程里的 `.editorconfig` 又覆盖它
    pub format: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CodeLensUserConfig {
    /// 在声明上方显示引用数。客户端自己会显示用法提示时可以关掉
    pub references: bool,
    /// 在类型 / 方法上方显示实现数
    pub implementations: bool,
    /// 点击 code lens 时执行的客户端命令，参数是 `[uri, position, locations]`
    /// （VS Code 的 `editor.action.showReferences` 的约定）。不设置时，VS Code 用这个命令，
    /// 其它客户端不带命令（只显示数量）
    pub command: Option<String>,
}

impl Default for CodeLensUserConfig {
    fn default() -> Self {
        CodeLensUserConfig {
            references: true,
            implementations: true,
            command: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MavenConfig {
    /// 本地仓库缺件时是否调用 `mvn`
    pub use_cli: bool,
    /// Maven 本地仓库的位置；不设置时按 Maven 的规则从 `settings.xml` 等处找
    pub local_repository: Option<PathBuf>,
    /// 代替 `~/.m2/settings.xml` 的设置文件（相当于 `mvn -s`）
    pub settings: Option<PathBuf>,
    /// 激活（`id`）和停用（`!id`）的 profile（相当于 `mvn -P`）
    pub profiles: Vec<String>,
}

impl Default for MavenConfig {
    fn default() -> Self {
        MavenConfig {
            use_cli: true,
            local_repository: None,
            settings: None,
            profiles: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GradleConfig {
    /// 是否允许运行 Gradle 来导入工程
    pub enabled: bool,
}

impl Default for GradleConfig {
    fn default() -> Self {
        GradleConfig { enabled: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CompletionUserConfig {
    pub auto_import: bool,
    pub unimported_types: bool,
    pub unimported_static_members: bool,
    pub postfix: bool,
    pub chain_limit: usize,
    pub limit: usize,
}

impl Default for CompletionUserConfig {
    fn default() -> Self {
        let defaults = CompletionConfig::default();
        CompletionUserConfig {
            auto_import: defaults.auto_import,
            unimported_types: defaults.unimported_types,
            unimported_static_members: defaults.unimported_static_members,
            postfix: defaults.postfix,
            chain_limit: defaults.chain_limit,
            limit: defaults.limit,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DiagnosticsUserConfig {
    pub semantic: bool,
    pub unused_imports: bool,
    pub unused_symbols: bool,
    pub inspections: bool,
    /// 整个工程的诊断（`workspace/diagnostic`）：`None` 表示工程不太大时才算
    pub workspace: Option<bool>,
}

impl Default for DiagnosticsUserConfig {
    fn default() -> Self {
        DiagnosticsUserConfig {
            semantic: true,
            unused_imports: true,
            unused_symbols: true,
            inspections: true,
            workspace: None,
        }
    }
}

/// 客户端是否支持 `workspace/diagnostic/refresh`。规范里的键是
/// `workspace.diagnostics.refreshSupport`，lsp-types 却把这个字段映射到 `workspace.diagnostic`，
/// 所以从原始 JSON 读；两种拼法都认。
fn diagnostic_refresh_support(raw_caps: &serde_json::Value) -> bool {
    ["diagnostics", "diagnostic"]
        .iter()
        .any(|key| raw_caps["workspace"][key]["refreshSupport"].as_bool() == Some(true))
}

#[derive(Debug, Clone)]
pub struct Config {
    pub user: UserConfig,
    pub encoding: PositionEncoding,
    pub snippets: bool,
    /// 客户端会主动拉取诊断（3.17 pull 模型）；否则由服务器推送
    pub pull_diagnostics: bool,
    pub work_done_progress: bool,
    pub dynamic_watchers: bool,
    pub hierarchical_symbols: bool,
    pub location_links: bool,
    pub label_details: bool,
    pub markdown_hover: bool,
    /// 签名帮助的参数 label 可以用 `[start, end]` 偏移（`labelOffsetSupport`），否则发字符串
    pub signature_label_offsets: bool,
    /// 签名帮助的文档可以用 Markdown（`documentationFormat` 没写或含 markdown）
    pub markdown_signature_docs: bool,
    /// 客户端支持在 `WorkspaceEdit` 里重命名文件
    pub rename_file_ops: bool,
    /// 客户端支持在 `WorkspaceEdit` 里新建文件
    pub create_file_ops: bool,
    /// 客户端支持 `workspace/diagnostic/refresh`
    pub diagnostic_refresh: bool,
    /// 客户端支持 `workspace/semanticTokens/refresh`
    pub semantic_tokens_refresh: bool,
    /// 客户端在 `experimental` 里声明了 `java-analyzer/springBeanMarkersChanged`
    pub spring_bean_markers_changed: bool,
    /// 客户端在 `experimental` 里声明了 `java-analyzer/springAopMarkersChanged`
    pub spring_aop_markers_changed: bool,
    /// 客户端在 `experimental` 里声明了 `java-analyzer/springEventMarkersChanged`
    pub spring_event_markers_changed: bool,
    /// 客户端在 `experimental` 里声明了 `java-analyzer/springConfigAssociationsChanged`
    pub spring_config_associations_changed: bool,
    /// `initialize` 里客户端报的名字
    pub client_name: Option<String>,
    /// 客户端支持 `workspace/applyEdit`
    pub apply_edit: bool,
    /// 客户端能显示不可用的代码操作和原因（`CodeAction.disabled`）
    pub code_action_disabled: bool,
    /// 客户端能用 `codeAction/resolve` 补上代码操作的 `edit`：列表里先不带修改
    pub code_action_resolve: bool,
}

impl Config {
    /// `raw_caps` 是 `initialize` 里原样的 `capabilities`：lsp-types 读错了的能力从这里取。
    pub fn new(
        caps: &ClientCapabilities,
        raw_caps: &serde_json::Value,
        options: Option<serde_json::Value>,
    ) -> Config {
        let text_document = caps.text_document.as_ref();
        let completion_item = text_document
            .and_then(|td| td.completion.as_ref())
            .and_then(|c| c.completion_item.as_ref());

        let encodings = caps
            .general
            .as_ref()
            .and_then(|g| g.position_encodings.as_ref());
        let encoding = if encodings.is_some_and(|list| list.contains(&PositionEncodingKind::UTF8)) {
            PositionEncoding::Utf8
        } else {
            PositionEncoding::Utf16
        };

        // 资源操作只在 `documentChanges` 里生效：两个能力都支持才能发送文件操作
        let workspace_edit = caps
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.workspace_edit.as_ref());
        let document_changes = workspace_edit
            .and_then(|edit| edit.document_changes)
            .unwrap_or(false);
        let resource_ops = workspace_edit.and_then(|edit| edit.resource_operations.as_ref());

        let signature_information = text_document
            .and_then(|td| td.signature_help.as_ref())
            .and_then(|s| s.signature_information.as_ref());

        let mut config = Config {
            user: UserConfig::default(),
            encoding,
            snippets: completion_item
                .and_then(|c| c.snippet_support)
                .unwrap_or(false),
            // 拉取模式要靠 `workspace/diagnostic/refresh` 通知客户端重新拉（导入完成、别的文件改了
            // 影响到这个文件）。客户端不支持时用推送：否则编辑之后它可能一直显示旧的诊断
            pull_diagnostics: text_document.is_some_and(|td| td.diagnostic.is_some())
                && diagnostic_refresh_support(raw_caps),
            work_done_progress: caps
                .window
                .as_ref()
                .and_then(|w| w.work_done_progress)
                .unwrap_or(false),
            dynamic_watchers: caps
                .workspace
                .as_ref()
                .and_then(|w| w.did_change_watched_files.as_ref())
                .and_then(|d| d.dynamic_registration)
                .unwrap_or(false),
            hierarchical_symbols: text_document
                .and_then(|td| td.document_symbol.as_ref())
                .and_then(|d| d.hierarchical_document_symbol_support)
                .unwrap_or(false),
            location_links: text_document
                .and_then(|td| td.definition.as_ref())
                .and_then(|d| d.link_support)
                .unwrap_or(false),
            label_details: completion_item
                .and_then(|c| c.label_details_support)
                .unwrap_or(false),
            markdown_hover: text_document
                .and_then(|td| td.hover.as_ref())
                .and_then(|h| h.content_format.as_ref())
                .is_none_or(|formats| formats.contains(&lsp_types::MarkupKind::Markdown)),
            signature_label_offsets: signature_information
                .and_then(|info| info.parameter_information.as_ref())
                .and_then(|param| param.label_offset_support)
                .unwrap_or(false),
            markdown_signature_docs: signature_information
                .and_then(|info| info.documentation_format.as_ref())
                .is_none_or(|formats| formats.contains(&lsp_types::MarkupKind::Markdown)),
            rename_file_ops: document_changes
                && resource_ops
                    .is_some_and(|ops| ops.contains(&lsp_types::ResourceOperationKind::Rename)),
            create_file_ops: document_changes
                && resource_ops
                    .is_some_and(|ops| ops.contains(&lsp_types::ResourceOperationKind::Create)),
            diagnostic_refresh: diagnostic_refresh_support(raw_caps),
            semantic_tokens_refresh: caps
                .workspace
                .as_ref()
                .and_then(|w| w.semantic_tokens.as_ref())
                .and_then(|s| s.refresh_support)
                .unwrap_or(false),
            spring_bean_markers_changed: raw_caps["experimental"]
                ["java-analyzer/springBeanMarkersChanged"]
                .as_bool()
                == Some(true),
            spring_aop_markers_changed: raw_caps["experimental"]
                ["java-analyzer/springAopMarkersChanged"]
                .as_bool()
                == Some(true),
            spring_event_markers_changed: raw_caps["experimental"]
                ["java-analyzer/springEventMarkersChanged"]
                .as_bool()
                == Some(true),
            spring_config_associations_changed: raw_caps["experimental"]
                ["java-analyzer/springConfigAssociationsChanged"]
                .as_bool()
                == Some(true),
            client_name: None,
            code_action_resolve: text_document
                .and_then(|td| td.code_action.as_ref())
                .and_then(|c| c.resolve_support.as_ref())
                .is_some_and(|r| r.properties.iter().any(|p| p == "edit")),
            apply_edit: caps
                .workspace
                .as_ref()
                .and_then(|w| w.apply_edit)
                .unwrap_or(false),
            code_action_disabled: text_document
                .and_then(|td| td.code_action.as_ref())
                .and_then(|c| c.disabled_support)
                .unwrap_or(false),
        };
        if let Some(options) = options {
            config.update(options);
        }
        config
    }

    /// 用户设置的源文件编码（`encoding`）：构建文件没有声明编码的模块按它读；
    /// 已声明的仍优先，合法的 UTF-8 仍按 UTF-8 读。认不出的名字当作没设置。
    pub fn fallback_encoding(&self) -> Option<&'static vfs::Encoding> {
        let label = self.user.encoding.as_deref()?;
        let encoding = vfs::encoding_for_label(label);
        if encoding.is_none() {
            tracing::warn!("不认识的源文件编码 {label}，按 UTF-8 读");
        }
        encoding
    }

    /// 用户配置里的代码风格（`format`），按 `.editorconfig` 的规则解读；数组、对象之类的值忽略。
    pub fn format_style(&self) -> ide::EditorConfig {
        ide::EditorConfig::from_pairs(self.user.format.iter().filter_map(|(key, value)| {
            let value = match value {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => b.to_string(),
                _ => return None,
            };
            Some((key.as_str(), value))
        }))
    }

    /// 点击 code lens 时执行的命令。
    pub fn code_lens_command(&self) -> Option<String> {
        if let Some(command) = &self.user.code_lens.command {
            return (!command.is_empty()).then(|| command.clone());
        }
        self.client_name
            .as_deref()
            .is_some_and(|name| name.contains("Visual Studio Code") || name.contains("VSCodium"))
            .then(|| "editor.action.showReferences".to_owned())
    }

    /// 应用新的用户配置。接受 `{ "java-analyzer": {...} }` 或直接的 `{...}`。
    /// 返回工程导入相关的选项是否变了（需要重新导入）。
    pub fn update(&mut self, value: serde_json::Value) -> bool {
        let value = match value {
            serde_json::Value::Object(mut map) if map.contains_key("java-analyzer") => map
                .remove("java-analyzer")
                .unwrap_or(serde_json::Value::Null),
            other => other,
        };
        if value.is_null() {
            return false;
        }
        match serde_json::from_value::<UserConfig>(value) {
            Ok(user) => {
                let reload = user.jdk_home != self.user.jdk_home
                    || user.encoding != self.user.encoding
                    || user.maven.use_cli != self.user.maven.use_cli
                    || user.maven.local_repository != self.user.maven.local_repository
                    || user.maven.settings != self.user.maven.settings
                    || user.maven.profiles != self.user.maven.profiles
                    || user.gradle.enabled != self.user.gradle.enabled;
                project_model::set_maven_setup(project_model::MavenSetup {
                    settings: user.maven.settings.clone(),
                    local_repository: user.maven.local_repository.clone(),
                    profiles: user.maven.profiles.clone(),
                });
                self.user = user;
                reload
            }
            Err(err) => {
                tracing::warn!("忽略无法解析的配置: {err}");
                false
            }
        }
    }

    pub fn completion(&self) -> CompletionConfig {
        let defaults = CompletionConfig::default();
        CompletionConfig {
            snippets: self.snippets,
            auto_import: self.user.completion.auto_import,
            unimported_types: self.user.completion.unimported_types,
            unimported_static_members: self.user.completion.unimported_static_members,
            postfix: self.user.completion.postfix,
            chain_limit: self.user.completion.chain_limit,
            limit: self.user.completion.limit.max(1),
            ..defaults
        }
    }

    pub fn diagnostics(&self) -> DiagnosticsConfig {
        DiagnosticsConfig {
            semantic: self.user.diagnostics.semantic,
            unused_imports: self.user.diagnostics.unused_imports,
            unused_symbols: self.user.diagnostics.unused_symbols,
            inspections: self.user.diagnostics.inspections,
        }
    }

    pub fn load_options(&self) -> LoadOptions {
        LoadOptions {
            jdk_home: self.user.jdk_home.clone(),
            maven_use_cli: self.user.maven.use_cli,
            gradle_allow_run: self.user.gradle.enabled,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::Config;

    fn config(raw_caps: serde_json::Value) -> Config {
        let caps = serde_json::from_value(raw_caps.clone()).unwrap();
        Config::new(&caps, &raw_caps, None)
    }

    #[test]
    fn encoding_option_is_parsed_and_triggers_reload() {
        let mut c = config(json!({}));
        assert_eq!(c.fallback_encoding(), None);
        assert!(c.update(json!({ "encoding": "GBK" })));
        assert_eq!(c.user.encoding.as_deref(), Some("GBK"));
        assert_eq!(c.fallback_encoding(), vfs::encoding_for_label("GBK"));
        // 同样的值再传一次不触发重新导入
        assert!(!c.update(json!({ "encoding": "GBK" })));
        // 包在 "java-analyzer" 键下也认
        assert!(c.update(json!({ "java-analyzer": { "encoding": "MS936" } })));
        assert_eq!(c.fallback_encoding(), vfs::encoding_for_label("GBK"));
    }

    #[test]
    fn maven_profiles_are_parsed_and_trigger_reload() {
        let mut c = config(json!({}));
        let selected = json!({ "maven": { "profiles": ["test", "!dev"] } });
        assert!(c.update(selected.clone()));
        assert_eq!(c.user.maven.profiles, ["test", "!dev"]);
        assert!(!c.update(selected));
        assert!(c.update(json!({})), "清空选择也要重新导入");
        assert!(c.user.maven.profiles.is_empty());
    }

    #[test]
    fn unknown_encoding_label_is_treated_as_unset() {
        let mut c = config(json!({}));
        c.update(json!({ "encoding": "not-an-encoding" }));
        assert_eq!(c.fallback_encoding(), None);
    }

    #[test]
    fn diagnostic_refresh_support_is_read_from_the_spec_key() {
        let caps = json!({ "workspace": { "diagnostics": { "refreshSupport": true } } });
        assert!(config(caps).diagnostic_refresh);
        // lsp-types 用的拼法也认
        let caps = json!({ "workspace": { "diagnostic": { "refreshSupport": true } } });
        assert!(config(caps).diagnostic_refresh);
        let caps = json!({ "workspace": { "diagnostics": { "refreshSupport": false } } });
        assert!(!config(caps).diagnostic_refresh);
        assert!(!config(json!({})).diagnostic_refresh);
    }

    /// 客户端声明了拉取诊断、却不支持 `workspace/diagnostic/refresh` 时，服务器推送诊断：
    /// 它没法得知其它文件的修改让这个文件的诊断变了（#704）。
    #[test]
    fn pull_diagnostics_need_refresh_support() {
        let caps = json!({
            "textDocument": { "diagnostic": {} },
            "workspace": { "diagnostics": { "refreshSupport": true } },
        });
        assert!(config(caps).pull_diagnostics);
        let caps = json!({ "textDocument": { "diagnostic": {} } });
        assert!(!config(caps).pull_diagnostics);
        let caps = json!({
            "textDocument": { "diagnostic": {} },
            "workspace": { "diagnostics": { "refreshSupport": false } },
        });
        assert!(!config(caps).pull_diagnostics);
    }

    #[test]
    fn signature_help_formats_follow_client_capabilities() {
        let c = config(json!({}));
        assert!(!c.signature_label_offsets);
        assert!(c.markdown_signature_docs);
        let info = json!({
            "documentationFormat": ["plaintext"],
            "parameterInformation": { "labelOffsetSupport": true },
        });
        let help = json!({ "signatureInformation": info });
        let c = config(json!({ "textDocument": { "signatureHelp": help } }));
        assert!(c.signature_label_offsets);
        assert!(!c.markdown_signature_docs);
    }

    #[test]
    fn chain_limit_is_parsed() {
        let mut c = config(json!({}));
        assert_eq!(c.completion().chain_limit, 10);
        c.update(json!({ "completion": { "chainLimit": 3 } }));
        assert_eq!(c.completion().chain_limit, 3);
        c.update(json!({ "java-analyzer": { "completion": { "chainLimit": 0 } } }));
        assert_eq!(c.completion().chain_limit, 0);
    }
}
