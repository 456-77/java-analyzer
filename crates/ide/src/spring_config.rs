//! Spring 配置项的整文档关联：配置文件里的键到绑定它的成员和读它的 Java 代码，
//! Java 文件里的引用到定义它的配置文件和绑定成员（`java-analyzer/springConfigAssociations`）。
//!
//! 复用 [`ide_db::spring`] 的解析（宽松绑定、占位符、`getProperty`、`@ConditionalOnProperty`）
//! 和 [`ide_db::spring_metadata`] 的元数据（`@ConfigurationProperties` 源码和
//! `spring-configuration-metadata.json`）。Java 代码里的引用先按文件收集成工作区查询，
//! 配置文件一侧再按键分组，避免每个键各扫一遍工作区。

use std::{collections::HashMap, sync::Arc};

use base_db::{workspace, Db, FileId, FileKind, ModuleId, ResourceFile, SourceFile};
use hir::{Definition, Semantics};
use ide_db::spring::{self, PropertyUse};
use ide_db::spring_metadata::{GroupMeta, KeyMatch, MetadataSet, PropertyDecl, PropertyMeta};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxToken, TextRange,
};

/// 一个文件的全部 Spring 配置关联。配置文件返回 `keys`，Java 文件返回 `uses`。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SpringConfigAssociations {
    pub keys: Vec<ConfigKey>,
    pub uses: Vec<ConfigUse>,
    /// 结果是否完整：依赖库里没打开的源码或元数据可能还有更多
    pub complete: bool,
}

/// 配置文件里的一项，以及和它关联的声明、读取位置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigKey {
    pub key: String,
    /// 键在配置文件里的范围
    pub range: TextRange,
    /// 标量值；YAML 里的映射和列表没有
    pub value: Option<String>,
    /// `application-dev.yml` 的 `dev`；默认文件为空
    pub profile: Option<String>,
    pub metadata: Option<ConfigMetadataInfo>,
    pub declarations: Vec<ConfigDeclaration>,
    pub uses: Vec<ConfigUseSite>,
}

/// Java 文件里引用配置键的一处（`@Value` 占位符、`getProperty` 的键、条件注解的名字）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigUse {
    pub key: String,
    /// 键在 Java 文件里的范围
    pub range: TextRange,
    pub kind: ConfigUseKind,
    pub metadata: Option<ConfigMetadataInfo>,
    pub declarations: Vec<ConfigDeclaration>,
    /// 定义这个键的配置文件（宽松绑定）
    pub definitions: Vec<ConfigDefinition>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfigUseKind {
    /// `@Value("${key}")`
    Value,
    /// `environment.getProperty("key")`
    Environment,
    /// `@ConditionalOnProperty(name = "key")`
    ConditionalOnProperty,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigMetadataInfo {
    pub ty: Option<String>,
    pub default: Option<String>,
    pub description: Option<String>,
    pub deprecated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfigDeclarationKind {
    /// `@ConfigurationProperties` 类里的字段或 setter
    ConfigurationProperties,
    /// 只来自 `spring-configuration-metadata.json`
    Metadata,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDeclaration {
    /// 源码里的声明位置；只有元数据时为空
    pub location: Option<(FileId, TextRange)>,
    pub kind: ConfigDeclarationKind,
    pub label: String,
}

/// 读取配置键的一处 Java 代码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigUseSite {
    pub file_id: FileId,
    pub key: String,
    pub range: TextRange,
    pub kind: ConfigUseKind,
    /// `SmsService.apiKey` 这样的类名 + 成员名
    pub label: String,
}

/// 一个定义配置键的配置文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDefinition {
    pub file_id: FileId,
    pub range: TextRange,
    pub value: Option<String>,
    pub profile: Option<String>,
}

/// 文件里的 Spring 配置关联。既不是 Spring 配置文件也不是 Java 源文件时返回空结果。
pub fn associations(db: &dyn Db, file_id: FileId) -> SpringConfigAssociations {
    if let Some(resource) = base_db::resource_file(db, file_id) {
        if spring::is_config_name(&resource.name) {
            return config_file_associations(db, &resource);
        }
    }
    if let Some(file) = base_db::source_file(db, file_id) {
        return java_file_associations(db, file);
    }
    SpringConfigAssociations {
        complete: true,
        ..SpringConfigAssociations::default()
    }
}

fn config_file_associations(db: &dyn Db, resource: &ResourceFile) -> SpringConfigAssociations {
    let mut properties = Vec::new();
    spring::parse_resource(resource, &mut properties);
    let uses = workspace_property_uses(db);
    let mut by_key: HashMap<String, Vec<&ConfigUseSite>> = HashMap::new();
    for site in uses.iter() {
        by_key
            .entry(spring::canonical(&site.key))
            .or_default()
            .push(site);
    }
    let set = MetadataSet::load(db, hir::Platform::of_resource(db, resource));
    // 和配置键的引用一样：Java 文件所在的模块能看到这个配置文件才算（测试模块也看得到主源码的配置）
    let mut sees_resource: HashMap<Option<ModuleId>, bool> = HashMap::new();
    let mut keys = Vec::with_capacity(properties.len());
    for property in properties {
        let (metadata, declarations) = resolve(db, &set, &property.key);
        let mut sites: Vec<ConfigUseSite> = by_key
            .get(&spring::canonical(&property.key))
            .into_iter()
            .flatten()
            .filter(|site| {
                let module = workspace_module(db, site.file_id);
                *sees_resource.entry(module).or_insert_with(|| {
                    spring::visible_resources(db, module)
                        .iter()
                        .any(|candidate| candidate.file_id == resource.file_id)
                })
            })
            .map(|site| (*site).clone())
            .collect();
        sites.sort_by_key(|site| (site.file_id.0, site.range.start(), site.range.end()));
        sites.dedup_by(|a, b| a.file_id == b.file_id && a.range == b.range && a.kind == b.kind);
        keys.push(ConfigKey {
            key: property.key,
            range: property.key_range,
            value: (!property.value.is_empty()).then_some(property.value),
            profile: profile_of(&property.file_name),
            metadata,
            declarations,
            uses: sites,
        });
    }
    SpringConfigAssociations {
        keys,
        uses: Vec::new(),
        complete: true,
    }
}

fn java_file_associations(db: &dyn Db, file: SourceFile) -> SpringConfigAssociations {
    let file_id = file.file_id(db);
    let module = workspace_module(db, file_id);
    let complete = matches!(
        base_db::file_entry(db, file_id).map(|entry| entry.kind),
        Some(FileKind::Workspace { .. })
    );
    let set = MetadataSet::load(db, hir::Platform::of_file(db, file));
    let mut uses = Vec::new();
    for site in file_property_uses(db, file).iter() {
        let (metadata, declarations) = resolve(db, &set, &site.key);
        let mut definitions: Vec<ConfigDefinition> =
            spring::matching_properties(db, module, &site.key)
                .into_iter()
                .map(|property| ConfigDefinition {
                    file_id: property.file_id,
                    range: property.key_range,
                    value: (!property.value.is_empty()).then_some(property.value),
                    profile: profile_of(&property.file_name),
                })
                .collect();
        definitions.sort_by_key(|definition| {
            (
                definition.file_id.0,
                definition.range.start(),
                definition.range.end(),
            )
        });
        definitions.dedup_by(|a, b| a.file_id == b.file_id && a.range == b.range);
        uses.push(ConfigUse {
            key: site.key.clone(),
            range: site.range,
            kind: site.kind,
            metadata,
            declarations,
            definitions,
        });
    }
    SpringConfigAssociations {
        keys: Vec::new(),
        uses,
        complete,
    }
}

fn resolve(
    db: &dyn Db,
    set: &MetadataSet,
    key: &str,
) -> (Option<ConfigMetadataInfo>, Vec<ConfigDeclaration>) {
    match set.resolve(key) {
        KeyMatch::Property(property) | KeyMatch::Within(property) => (
            Some(metadata_info(property)),
            property_declarations(db, property),
        ),
        KeyMatch::Group(group) | KeyMatch::WithinGroup(group) => (
            Some(ConfigMetadataInfo {
                ty: group.ty.clone(),
                default: None,
                description: None,
                deprecated: false,
            }),
            group_declarations(db, group),
        ),
        KeyMatch::Unknown { .. } => (None, Vec::new()),
    }
}

fn metadata_info(property: &PropertyMeta) -> ConfigMetadataInfo {
    ConfigMetadataInfo {
        ty: property.ty.clone(),
        default: property.default_value.clone(),
        description: property.description.clone(),
        deprecated: property.deprecation.is_some(),
    }
}

fn property_declarations(db: &dyn Db, property: &PropertyMeta) -> Vec<ConfigDeclaration> {
    if let Some(decl) = property.decl {
        let definition = match decl {
            PropertyDecl::Field(field) => Definition::Field(field),
            PropertyDecl::Setter(method) => Definition::Method(method),
        };
        if let Some(source) = definition.source(db) {
            let member = definition
                .name(db)
                .map(|name| name.to_string())
                .unwrap_or_default();
            let owner = property
                .source_type
                .as_deref()
                .map(class_display)
                .unwrap_or_default();
            return vec![ConfigDeclaration {
                location: Some((source.file.file_id(db), source.focus_range)),
                kind: ConfigDeclarationKind::ConfigurationProperties,
                label: join_label(&owner, &member),
            }];
        }
    }
    vec![ConfigDeclaration {
        location: None,
        kind: ConfigDeclarationKind::Metadata,
        label: property
            .source_type
            .as_deref()
            .map(class_display)
            .unwrap_or_else(|| "spring-configuration-metadata.json".to_owned()),
    }]
}

fn group_declarations(db: &dyn Db, group: &GroupMeta) -> Vec<ConfigDeclaration> {
    if let Some(class) = group.class {
        let definition = Definition::Class(class);
        if let Some(source) = definition.source(db) {
            let name = definition
                .name(db)
                .map(|name| name.to_string())
                .unwrap_or_default();
            return vec![ConfigDeclaration {
                location: Some((source.file.file_id(db), source.focus_range)),
                kind: ConfigDeclarationKind::ConfigurationProperties,
                label: group.source_type.clone().unwrap_or(name),
            }];
        }
    }
    vec![ConfigDeclaration {
        location: None,
        kind: ConfigDeclarationKind::Metadata,
        label: group
            .source_type
            .as_deref()
            .map(class_display)
            .unwrap_or_else(|| "spring-configuration-metadata.json".to_owned()),
    }]
}

fn join_label(owner: &str, member: &str) -> String {
    match (owner.is_empty(), member.is_empty()) {
        (false, false) => format!("{owner}.{member}"),
        (false, true) => owner.to_owned(),
        (true, false) => member.to_owned(),
        (true, true) => String::new(),
    }
}

fn class_display(name: &str) -> String {
    name.replace('$', ".")
}

fn profile_of(file_name: &str) -> Option<String> {
    let name = file_name.rsplit('/').next().unwrap_or(file_name);
    let stem = name
        .strip_suffix(".properties")
        .or_else(|| name.strip_suffix(".yml"))
        .or_else(|| name.strip_suffix(".yaml"))?;
    let profile = stem.strip_prefix("application-")?;
    (!profile.is_empty()).then(|| profile.to_owned())
}

fn workspace_module(db: &dyn Db, file_id: FileId) -> Option<ModuleId> {
    match base_db::file_entry(db, file_id)?.kind {
        FileKind::Workspace { module, .. } => module,
        FileKind::Library { .. } => None,
    }
}

/// 一个文件里引用配置键的地方。
#[salsa::tracked]
fn file_property_uses(db: &dyn Db, file: SourceFile) -> Arc<Vec<ConfigUseSite>> {
    let text = file.text(db);
    if !text.contains("Value") && !text.contains("Property") {
        return Arc::new(Vec::new());
    }
    let file_id = file.file_id(db);
    let root = base_db::parse(db, file).syntax_node();
    let sema = Semantics::new(db);
    let mut out = Vec::new();
    for token in root
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .filter(|token| token.kind() == SyntaxKind::STRING_LITERAL)
    {
        // 接收者的类型推断放到键匹配之后再做
        match spring::property_use(&token, |_| true) {
            Some(PropertyUse::Value(list)) => {
                let label = site_label(&token);
                out.extend(list.into_iter().map(|placeholder| ConfigUseSite {
                    file_id,
                    key: placeholder.key,
                    range: placeholder.key_range,
                    kind: ConfigUseKind::Value,
                    label: label.clone(),
                }));
            }
            Some(PropertyUse::Lookup(placeholder)) => {
                if matches!(
                    spring::property_use(&token, |receiver| {
                        spring::is_environment(db, &sema, file, receiver)
                    }),
                    Some(PropertyUse::Lookup(_))
                ) {
                    out.push(ConfigUseSite {
                        file_id,
                        key: placeholder.key,
                        range: placeholder.key_range,
                        kind: ConfigUseKind::Environment,
                        label: site_label(&token),
                    });
                }
            }
            Some(PropertyUse::Condition(placeholder, annotation))
                if spring::is_conditional_on_property(db, &sema, file, &annotation) =>
            {
                out.push(ConfigUseSite {
                    file_id,
                    key: placeholder.key,
                    range: placeholder.key_range,
                    kind: ConfigUseKind::ConditionalOnProperty,
                    label: site_label(&token),
                });
            }
            // 不是 Spring Boot 的 `@ConditionalOnProperty`：不算配置引用
            Some(PropertyUse::Condition(..)) | None => {}
        }
    }
    Arc::new(out)
}

/// 工作区 Java 源码里引用配置键的全部位置。
#[salsa::tracked]
pub(crate) fn workspace_property_uses(db: &dyn Db) -> Arc<Vec<ConfigUseSite>> {
    let files = workspace(db).files(db);
    let mut out = Vec::new();
    for (_, file) in files.workspace_files() {
        db.unwind_if_revision_cancelled();
        out.extend(file_property_uses(db, file).iter().cloned());
    }
    Arc::new(out)
}

/// 引用所在的类名 + 成员名（`SmsService.apiKey`），供客户端显示。
fn site_label(token: &SyntaxToken) -> String {
    let mut owner = None;
    let mut member = None;
    let mut node = token.parent();
    while let Some(current) = node {
        match current.kind() {
            SyntaxKind::METHOD_DECL if member.is_none() => {
                member = ast::MethodDecl::cast(current.clone())
                    .and_then(|method| method.name())
                    .map(|name| name.text().to_string());
            }
            SyntaxKind::FIELD_DECL if member.is_none() => {
                member = ast::FieldDecl::cast(current.clone())
                    .and_then(|field| field.declarators().next())
                    .and_then(|declarator| declarator.name())
                    .map(|name| name.text().to_string());
            }
            SyntaxKind::CLASS_BODY => {
                owner = current
                    .parent()
                    .and_then(ast::TypeDecl::cast)
                    .and_then(|decl| decl.name())
                    .map(|name| name.text().to_string());
                break;
            }
            kind if ast::TypeDecl::can_cast(kind) => {
                owner = ast::TypeDecl::cast(current.clone())
                    .and_then(|decl| decl.name())
                    .map(|name| name.text().to_string());
                break;
            }
            _ => {}
        }
        node = current.parent();
    }
    match (owner, member) {
        (Some(owner), Some(member)) => format!("{owner}.{member}"),
        (Some(owner), None) => owner,
        (None, Some(member)) => member,
        (None, None) => String::new(),
    }
}
