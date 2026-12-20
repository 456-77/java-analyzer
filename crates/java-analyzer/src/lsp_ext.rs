//! LSP 之外的扩展请求。

use lsp_types::{Location, Position, TextDocumentIdentifier, Url, WorkspaceEdit};
use serde::{Deserialize, Serialize};

/// `java-analyzer/classFile`：按 class 文件的位置（jar / jmod / 目录 + 条目名）或类的二进制名，
/// 找到可以打开的源码文件。依赖库和 JDK 的类物化成磁盘上的文件（和跳转定义一样），
/// 工作区里的类返回它的源文件。都找不到时，读 `archive`（加 `entry`）直接指定的 class 文件生成桩代码。
/// 无法物化时结果为 `null`。
pub enum ClassFile {}

impl lsp_types::request::Request for ClassFile {
    type Params = ClassFileParams;
    type Result = Option<ClassFileResult>;
    const METHOD: &'static str = "java-analyzer/classFile";
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassFileParams {
    /// jar、jmod、JDK 的 `lib/modules`、class 文件目录或单个 class 文件（路径或 `file:` URI）
    #[serde(default)]
    pub archive: Option<String>,
    /// 容器里的条目，例如 `com/google/common/collect/ImmutableList.class`
    #[serde(default)]
    pub entry: Option<String>,
    /// 类的二进制名，例如 `java.util.ArrayList$Itr`
    #[serde(default)]
    pub binary_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ClassFileResult {
    pub uri: Url,
}

/// `java-analyzer/sourceOrigin`：跳进依赖库 / JDK 的类时打开的缓存文件（[`ClassFile`]、跳转定义等
/// 返回的 `file://` URI）来自哪个归档的哪个条目，供编辑器在库列表里定位。不是这类文件时为 `null`。
pub enum SourceOrigin {}

impl lsp_types::request::Request for SourceOrigin {
    type Params = SourceOriginParams;
    type Result = Option<SourceOriginResult>;
    const METHOD: &'static str = "java-analyzer/sourceOrigin";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceOriginParams {
    pub uri: Url,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceOriginResult {
    /// 文件内容所在的归档：源码包（sources jar、JDK 的 `src.zip`），没有源码时是类所在的 jar 或目录
    pub archive: Url,
    /// 归档里的条目，例如 `java.base/java/util/ArrayList.java`、`org/demo/Bar.class`
    pub entry: String,
    /// `archive` 是源码包时，对应的二进制 jar
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_archive: Option<Url>,
    /// 文件是由类文件生成的桩代码
    pub decompiled: bool,
}

/// `java-analyzer/attachSources`：给依赖库的 jar 挂上源码包（编辑器里下载了源码、或者用户手动选了
/// 源码包之后）。已经生成的桩文件就地换成源码，之后的跳转打开源码；挂上的源码包在重新导入工程后保留。
pub enum AttachSources {}

impl lsp_types::request::Request for AttachSources {
    type Params = AttachSourcesParams;
    type Result = AttachSourcesResult;
    const METHOD: &'static str = "java-analyzer/attachSources";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachSourcesParams {
    /// 类所在的 jar（路径或 `file:` URI）
    pub archive: String,
    /// 源码包（sources jar 或 zip）；不给时在本地找 jar 旁边的 `-sources.jar`（不下载）
    #[serde(default)]
    pub sources: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachSourcesResult {
    /// 找到了源码包并挂上了
    pub attached: bool,
    /// 挂上的源码包
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Url>,
}

/// `java-analyzer/replaceLibraries`：替换服务器拥有的外部库快照（编译好的 Kotlin 类、
/// 注解处理器输出等）。完整替换：这次没列出的项目不再拥有外部库，空数组表示全部撤回。
/// 快照在工程重新导入后仍然保留，客户端在服务器重启后重新发一次。
pub enum ReplaceLibraries {}

impl lsp_types::request::Request for ReplaceLibraries {
    type Params = ReplaceLibrariesParams;
    type Result = ReplaceLibrariesResult;
    const METHOD: &'static str = "java-analyzer/replaceLibraries";
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceLibrariesParams {
    #[serde(default)]
    pub projects: Vec<ReplaceLibrariesProject>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceLibrariesProject {
    /// 模块根，或者模块里的任意文件 / 目录
    pub uri: Url,
    #[serde(default)]
    pub libraries: Vec<ReplaceLibrariesLibrary>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceLibrariesLibrary {
    /// 绝对路径或 `file:` URI；jar，或者递归包含 class 文件的目录
    pub path: String,
    /// 只用于测试代码；省略时为 `false`
    #[serde(default)]
    pub test: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceLibrariesResult {
    /// 外部库集合发生变化的模块数
    pub changed: u32,
    /// 对应到模块的项目数
    pub projects: u32,
    /// 加入类路径的不同库路径数
    pub libraries: u32,
    /// 请求里还不存在的路径（构建产物可能还没生成）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    /// 不属于任何模块的项目 URI
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<Url>,
}

/// `java-analyzer/springBeanMarkers`：一个已打开文件里的全部 Spring 注入关系，两个方向一次给出，
/// 供编辑器画行侧图标（不用每个注入点各发一次 `textDocument/implementation`）。
pub enum SpringBeanMarkers {}

impl lsp_types::request::Request for SpringBeanMarkers {
    type Params = SpringBeanMarkersParams;
    type Result = SpringBeanMarkersResult;
    const METHOD: &'static str = "java-analyzer/springBeanMarkers";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringBeanMarkersParams {
    pub text_document: lsp_types::TextDocumentIdentifier,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SpringBeanMarkersResult {
    pub markers: Vec<SpringBeanMarker>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SpringBeanMarker {
    /// 字段名、形参名、类名或 `@Bean` 方法名
    pub range: lsp_types::Range,
    pub name: String,
    pub direction: SpringBeanDirection,
    pub targets: Vec<SpringBeanTarget>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SpringBeanDirection {
    ToBean,
    ToInjectionPoint,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SpringBeanTarget {
    pub location: lsp_types::Location,
    pub label: String,
    pub resolution: SpringBeanResolution,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SpringBeanResolution {
    Resolved,
    Candidate,
}

/// `java-analyzer/springBeanMarkersChanged`：服务器应用了 Java 或构建文件的修改、或导入完成后发出，
/// 客户端重新请求可见文件的标记。只发给在 `capabilities.experimental` 里声明了它的客户端。
pub enum SpringBeanMarkersChanged {}

impl lsp_types::notification::Notification for SpringBeanMarkersChanged {
    type Params = serde_json::Value;
    const METHOD: &'static str = "java-analyzer/springBeanMarkersChanged";
}

/// `java-analyzer/springAopMarkers`：一个已打开文件里的全部 Spring AOP 关系，两个方向一次给出，
/// 供编辑器画行侧图标（不用每个方法各发一次请求）。
pub enum SpringAopMarkers {}

impl lsp_types::request::Request for SpringAopMarkers {
    type Params = SpringAopMarkersParams;
    type Result = SpringAopMarkersResult;
    const METHOD: &'static str = "java-analyzer/springAopMarkers";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringAopMarkersParams {
    pub text_document: lsp_types::TextDocumentIdentifier,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SpringAopMarkersResult {
    pub markers: Vec<SpringAopMarker>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringAopMarker {
    /// 被通知的方法名或 advice 方法名
    pub range: lsp_types::Range,
    pub name: String,
    pub direction: SpringAopDirection,
    /// 目标个数，总是大于 0（数量为 0 的标记不会列出）
    pub target_count: u32,
    /// `toAdvice` 的目标，内联在标记里；`toAdvised` 总是空的，目标由
    /// `java-analyzer/springAopAdvised` 按需取
    pub targets: Vec<SpringAopTarget>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SpringAopDirection {
    ToAdvice,
    ToAdvised,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringAopTarget {
    pub location: lsp_types::Location,
    pub label: String,
    /// 指向 advice 方法时是 advice 的种类；指向被通知的方法时是 `null`
    pub advice_kind: Option<SpringAopAdviceKind>,
    /// 切面的 Spring order；不知道时是 `null`（指向被通知的方法时也是 `null`）
    pub order: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SpringAopAdviceKind {
    Before,
    After,
    AfterReturning,
    AfterThrowing,
    Around,
}

/// `java-analyzer/springAopAdvised`：一个 advice 方法通知到的全部方法。`springAopMarkers` 里
/// 的 `toAdvised` 标记只给目标数量（可能几万个），客户端在用户点开标记时用这个请求取目标。
pub enum SpringAopAdvised {}

impl lsp_types::request::Request for SpringAopAdvised {
    type Params = SpringAopAdvisedParams;
    type Result = SpringAopAdvisedResult;
    const METHOD: &'static str = "java-analyzer/springAopAdvised";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringAopAdvisedParams {
    pub text_document: lsp_types::TextDocumentIdentifier,
    /// advice 方法名上的位置（就是标记的 `range.start`）
    pub position: lsp_types::Position,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SpringAopAdvisedResult {
    /// 位置不在 advice 方法名上时为空
    pub targets: Vec<SpringAopTarget>,
}

/// `java-analyzer/springAopMarkersChanged`：服务器应用了 Java 或构建文件的修改、或导入完成后发出，
/// 客户端重新请求可见文件的标记。只发给在 `capabilities.experimental` 里声明了它的客户端。
pub enum SpringAopMarkersChanged {}

impl lsp_types::notification::Notification for SpringAopMarkersChanged {
    type Params = serde_json::Value;
    const METHOD: &'static str = "java-analyzer/springAopMarkersChanged";
}

/// `java-analyzer/springEventMarkers`：一个已打开文件里的全部 Spring 事件发布处和监听器，两个方向
/// 一次给出，供编辑器画行侧图标。
pub enum SpringEventMarkers {}

impl lsp_types::request::Request for SpringEventMarkers {
    type Params = SpringEventMarkersParams;
    type Result = SpringEventMarkersResult;
    const METHOD: &'static str = "java-analyzer/springEventMarkers";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringEventMarkersParams {
    pub text_document: lsp_types::TextDocumentIdentifier,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SpringEventMarkersResult {
    pub markers: Vec<SpringEventMarker>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SpringEventMarker {
    /// 发布处的 `publishEvent`，或监听器的方法名 / 类名
    pub range: lsp_types::Range,
    pub name: String,
    pub direction: SpringEventDirection,
    /// 总是非空（没有目标的标记不会列出）
    pub targets: Vec<SpringEventTarget>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SpringEventDirection {
    ToListener,
    ToPublisher,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SpringEventTarget {
    pub location: lsp_types::Location,
    pub label: String,
}

/// `java-analyzer/springEventMarkersChanged`：服务器应用了 Java 或构建文件的修改、或导入完成后发出，
/// 客户端重新请求可见文件的标记。只发给在 `capabilities.experimental` 里声明了它的客户端。
pub enum SpringEventMarkersChanged {}

impl lsp_types::notification::Notification for SpringEventMarkersChanged {
    type Params = serde_json::Value;
    const METHOD: &'static str = "java-analyzer/springEventMarkersChanged";
}

/// 对话框驱动的提取接口：`Info` 返回候选名、包和成员，`extractInterface` 返回编辑和问题。
/// 服务器不保存状态：`Edit` 必须由当前文档内容重新计算，不依赖 `Info` 被调用过。
pub enum ExtractInterfaceInfo {}
pub enum ExtractInterface {}

impl lsp_types::request::Request for ExtractInterfaceInfo {
    type Params = ExtractInterfaceInfoParams;
    type Result = Option<ExtractInterfaceInfoResult>;
    const METHOD: &'static str = "java-analyzer/extractInterfaceInfo";
}

impl lsp_types::request::Request for ExtractInterface {
    type Params = ExtractInterfaceParams;
    type Result = ExtractInterfaceResult;
    const METHOD: &'static str = "java-analyzer/extractInterface";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractInterfaceInfoParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractInterfaceInfoResult {
    /// 建议的接口名
    pub interface_name: String,
    pub members: Vec<ExtractInterfaceMember>,
    /// 可以放置新接口的包，当前包排在最前。
    pub packages: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractInterfaceMember {
    pub name: String,
    pub type_name: String,
    /// 方法的参数类型。
    pub parameters: Option<Vec<String>>,
    /// Info 返回、Edit 原样传回的成员标识：方法名加形参类型，如 `put(String,int)`。
    pub handle_identifier: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractInterfaceParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
    pub name: String,
    /// 不设置时为类所在的包；目前也只能是这个包
    #[serde(default)]
    pub package: Option<String>,
    /// 空表示全部成员。
    #[serde(default)]
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractInterfaceResult {
    pub edit: Option<WorkspaceEdit>,
    pub problems: Vec<RefactorProblem>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RefactorProblem {
    pub severity: RefactorSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RefactorSeverity {
    Error,
    Warning,
}

/// 对话框驱动的修改签名：`Info` 返回当前签名，`changeSignature` 返回编辑和问题。
/// 服务器不保存状态：`Edit` 必须由当前文档内容重新计算，不依赖 `Info` 被调用过。
pub enum ChangeSignatureInfo {}
pub enum ChangeSignature {}

impl lsp_types::request::Request for ChangeSignatureInfo {
    type Params = ChangeSignatureInfoParams;
    type Result = Option<ChangeSignatureInfoResult>;
    const METHOD: &'static str = "java-analyzer/changeSignatureInfo";
}

impl lsp_types::request::Request for ChangeSignature {
    type Params = ChangeSignatureParams;
    type Result = ChangeSignatureResult;
    const METHOD: &'static str = "java-analyzer/changeSignature";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureInfoParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureInfoResult {
    pub is_constructor: bool,
    /// `public`、`protected`、`private`，包内可见时为空
    pub modifier: String,
    /// 构造器为空
    pub return_type: String,
    pub method_name: String,
    pub parameters: Vec<ChangeSignatureParameter>,
    pub exceptions: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureParameter {
    pub name: String,
    /// 类型原文；可变参数以 `...` 结尾
    #[serde(rename = "type")]
    pub type_name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
    #[serde(default)]
    pub is_constructor: bool,
    pub modifier: String,
    pub return_type: String,
    pub method_name: String,
    pub parameters: Vec<ChangeSignatureParameterEdit>,
    #[serde(default)]
    pub exceptions: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureParameterEdit {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    /// 只有新增的形参需要：调用处传入的默认实参
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureResult {
    pub edit: Option<WorkspaceEdit>,
    pub problems: Vec<RefactorProblem>,
}

/// 对话框驱动的 Invert Boolean：`Info` 返回光标处的布尔符号、建议的新名字和问题，
/// `invertBoolean` 按新名字返回编辑和问题。服务器不保存状态。
pub enum InvertBooleanInfo {}
pub enum InvertBoolean {}

impl lsp_types::request::Request for InvertBooleanInfo {
    type Params = InvertBooleanInfoParams;
    type Result = Option<InvertBooleanInfoResult>;
    const METHOD: &'static str = "java-analyzer/invertBooleanInfo";
}

impl lsp_types::request::Request for InvertBoolean {
    type Params = InvertBooleanParams;
    type Result = InvertBooleanResult;
    const METHOD: &'static str = "java-analyzer/invertBoolean";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InvertBooleanInfoParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InvertBooleanKind {
    Local,
    Parameter,
    Field,
    Method,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InvertBooleanInfoResult {
    pub kind: InvertBooleanKind,
    pub name: String,
    pub suggested_name: String,
    /// 按建议的名字计算时遇到的问题（比如不能改写的用法）
    pub problems: Vec<RefactorProblem>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InvertBooleanParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
    pub new_name: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InvertBooleanResult {
    pub edit: Option<WorkspaceEdit>,
    pub problems: Vec<RefactorProblem>,
}

/// 对话框驱动的 Introduce Parameter Object：`Info` 返回光标处方法的形参、建议的类名和问题，
/// `introduceParameterObject` 按对话框的选择返回编辑和问题。服务器不保存状态。
pub enum IntroduceParameterObjectInfo {}
pub enum IntroduceParameterObject {}

impl lsp_types::request::Request for IntroduceParameterObjectInfo {
    type Params = IntroduceParameterObjectInfoParams;
    type Result = Option<IntroduceParameterObjectInfoResult>;
    const METHOD: &'static str = "java-analyzer/introduceParameterObjectInfo";
}

impl lsp_types::request::Request for IntroduceParameterObject {
    type Params = IntroduceParameterObjectParams;
    type Result = IntroduceParameterObjectResult;
    const METHOD: &'static str = "java-analyzer/introduceParameterObject";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntroduceParameterObjectInfoParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntroduceParameterObjectInfoResult {
    pub is_constructor: bool,
    pub method_name: String,
    /// 所有形参；可变参数以 `...` 结尾，不能收进对象
    pub parameters: Vec<ChangeSignatureParameter>,
    pub suggested_class_name: String,
    pub suggested_parameter_name: String,
    /// 新类所在的包，也就是方法所在的包（目前只能建在这个包里）
    pub package: String,
    /// 按建议的类名和全部可选形参计算时遇到的问题
    pub problems: Vec<RefactorProblem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ParameterObjectKind {
    Record,
    Class,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntroduceParameterObjectParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
    /// 要收进对象的形参名
    pub parameters: Vec<String>,
    pub class_name: String,
    #[serde(default)]
    pub package: Option<String>,
    pub kind: ParameterObjectKind,
    /// 方法里新形参的名字；缺省时用类名首字母小写
    #[serde(default)]
    pub parameter_name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntroduceParameterObjectResult {
    pub edit: Option<WorkspaceEdit>,
    pub problems: Vec<RefactorProblem>,
}

/// Stateless requests for the dialog-driven Extract Superclass refactoring.
pub enum ExtractSuperclassInfo {}
pub enum ExtractSuperclass {}

impl lsp_types::request::Request for ExtractSuperclassInfo {
    type Params = ExtractSuperclassInfoParams;
    type Result = Option<ExtractSuperclassInfoResult>;
    const METHOD: &'static str = "java-analyzer/extractSuperclassInfo";
}

impl lsp_types::request::Request for ExtractSuperclass {
    type Params = ExtractSuperclassParams;
    type Result = ExtractSuperclassResult;
    const METHOD: &'static str = "java-analyzer/extractSuperclass";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractSuperclassInfoParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractSuperclassInfoResult {
    pub class_name: String,
    pub suggested_name: String,
    pub package: String,
    pub members: Vec<HierarchyMemberResult>,
    pub problems: Vec<RefactorProblem>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractSuperclassParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
    pub name: String,
    #[serde(default)]
    pub package: Option<String>,
    /// IDs from Info, not the displayed member names.
    pub members: Vec<String>,
    /// Selected methods whose implementations stay in the original class.
    #[serde(default)]
    pub abstract_members: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractSuperclassResult {
    pub edit: Option<WorkspaceEdit>,
    pub problems: Vec<RefactorProblem>,
}

/// 对话框驱动的 Pull Members Up / Push Members Down。`Info` 返回类、目标成员和可去的位置；
/// `pullUp` / `pushDown` 按当前文本重新计算，服务器不保存状态。
pub enum PullUpInfo {}
pub enum PullUp {}
pub enum PushDownInfo {}
pub enum PushDown {}

impl lsp_types::request::Request for PullUpInfo {
    type Params = HierarchyInfoParams;
    type Result = Option<HierarchyInfoResult>;
    const METHOD: &'static str = "java-analyzer/pullUpInfo";
}

impl lsp_types::request::Request for PullUp {
    type Params = HierarchyEditParams;
    type Result = HierarchyResult;
    const METHOD: &'static str = "java-analyzer/pullUp";
}

impl lsp_types::request::Request for PushDownInfo {
    type Params = HierarchyInfoParams;
    type Result = Option<HierarchyInfoResult>;
    const METHOD: &'static str = "java-analyzer/pushDownInfo";
}

impl lsp_types::request::Request for PushDown {
    type Params = HierarchyEditParams;
    type Result = HierarchyResult;
    const METHOD: &'static str = "java-analyzer/pushDown";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyInfoParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyInfoResult {
    pub class_name: String,
    pub targets: Vec<HierarchyTargetResult>,
    pub members: Vec<HierarchyMemberResult>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyTargetResult {
    pub id: String,
    pub name: String,
    pub qualified_name: String,
    pub interface: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HierarchyMemberKind {
    Field,
    Method,
    Type,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyMemberResult {
    pub id: String,
    pub label: String,
    pub kind: HierarchyMemberKind,
    pub selected: bool,
    pub abstractable: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyEditParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
    /// pullUp 的目标；pushDown 忽略。
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub members: Vec<HierarchyChoice>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyChoice {
    pub id: String,
    #[serde(default)]
    pub make_abstract: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HierarchyResult {
    pub edit: Option<WorkspaceEdit>,
    pub problems: Vec<RefactorProblem>,
}

/// 对话框驱动的 Move：`Info` 返回元素种类和可去的目标，`move` 返回编辑和问题。
/// 服务器不保存状态：`Edit` 必须由当前文档内容重新计算，不依赖 `Info` 被调用过。
pub enum MoveInfo {}
pub enum Move {}

impl lsp_types::request::Request for MoveInfo {
    type Params = MoveInfoParams;
    type Result = Option<MoveInfoResult>;
    const METHOD: &'static str = "java-analyzer/moveInfo";
}

impl lsp_types::request::Request for Move {
    type Params = MoveParams;
    type Result = MoveResult;
    const METHOD: &'static str = "java-analyzer/move";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveInfoParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MoveKind {
    #[default]
    Type,
    StaticMember,
    InstanceMethod,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveInfoResult {
    pub kind: MoveKind,
    pub label: String,
    pub top_level: bool,
    pub destinations: Vec<MoveDestination>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveDestination {
    pub kind: String,
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_type: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_field: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
    pub kind: MoveKind,
    pub destination: MoveDestinationChoice,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveDestinationChoice {
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveResult {
    pub edit: Option<WorkspaceEdit>,
    pub problems: Vec<RefactorProblem>,
}

/// 服务器在 `capabilities.experimental` 里声明了它，说明 [`FindUsages`] 的 `scope: "all"`
/// 会搜索类路径上全部依赖库的类，而不只是用户打开的库源码。
pub const FIND_USAGES_IN_LIBRARIES: &str = "java-analyzer/findUsagesInLibraries";

/// `java-analyzer/findUsages`：语义查找用法，带上访问方式和用法种类。
pub enum FindUsages {}

impl lsp_types::request::Request for FindUsages {
    type Params = FindUsagesParams;
    type Result = Option<FindUsagesResult>;
    const METHOD: &'static str = "java-analyzer/findUsages";
}

/// `java-analyzer/springConfigAssociations`：一个已打开文件的 Spring 配置关联，两个方向一次给出。
/// 配置文件返回 `keys`（每个键绑定到哪个 `@ConfigurationProperties` 成员、被哪些 Java 代码读取），
/// Java 文件返回 `uses`（每个 `@Value` / `getProperty` / `@ConditionalOnProperty` 引用定义在哪些
/// 配置文件里、绑定到哪个成员）。
pub enum SpringConfigAssociations {}

impl lsp_types::request::Request for SpringConfigAssociations {
    type Params = SpringConfigAssociationsParams;
    type Result = SpringConfigAssociationsResult;
    const METHOD: &'static str = "java-analyzer/springConfigAssociations";
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FindUsagesParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Position,
    /// 搜索范围，默认只搜工作区源码。
    #[serde(default)]
    pub scope: UsagesScope,
    #[serde(default)]
    pub include_declaration: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UsagesScope {
    /// 工作区源码。
    #[default]
    Sources,
    /// 再加上类路径上依赖库的源码：没有源码的类按字节码反编译。
    /// 依赖库里的符号只搜可能引用它的库类（见 [`FIND_USAGES_IN_LIBRARIES`]）。
    All,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringConfigAssociationsParams {
    pub text_document: TextDocumentIdentifier,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FindUsagesResult {
    pub usages: Vec<Usage>,
    /// `false`：还有没打开、因而没搜到的库源码，结果可能不完整。
    pub complete: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringConfigAssociationsResult {
    /// 配置文件里的键
    #[serde(default)]
    pub keys: Vec<SpringConfigKey>,
    /// Java 文件里的引用
    #[serde(default)]
    pub uses: Vec<SpringConfigUse>,
    /// 结果是否完整：依赖库里没打开的源码或元数据可能还有更多
    pub complete: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub location: Location,
    pub access: UsageAccess,
    pub kind: UsageKind,
    #[serde(default)]
    pub declaration: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringConfigKey {
    pub key: String,
    /// 键在配置文件里的范围
    pub range: lsp_types::Range,
    /// 标量值；YAML 里的映射和列表没有
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// `application-dev.yml` 的 `dev`；默认文件为空
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<SpringConfigMetadata>,
    #[serde(default)]
    pub declarations: Vec<SpringConfigDeclaration>,
    /// 读取这个键的 Java 代码
    #[serde(default)]
    pub uses: Vec<SpringConfigUseSite>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringConfigUse {
    pub key: String,
    /// 键在 Java 文件里的范围
    pub range: lsp_types::Range,
    pub kind: SpringConfigUseKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<SpringConfigMetadata>,
    #[serde(default)]
    pub declarations: Vec<SpringConfigDeclaration>,
    /// 定义这个键的配置文件（宽松绑定）
    #[serde(default)]
    pub definitions: Vec<SpringConfigDefinition>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UsageAccess {
    Read,
    Write,
    ReadWrite,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SpringConfigUseKind {
    /// `@Value("${key}")`
    Value,
    /// `environment.getProperty("key")`
    Environment,
    /// `@ConditionalOnProperty(name = "key")`
    ConditionalOnProperty,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringConfigMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub deprecated: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringConfigDeclaration {
    /// 源码里的声明位置；只有元数据时为空
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    pub kind: SpringConfigDeclarationKind,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UsageKind {
    Field,
    Getter,
    Setter,
    Builder,
    Method,
    Type,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SpringConfigDeclarationKind {
    /// `@ConfigurationProperties` 类里的字段或 setter
    ConfigurationProperties,
    /// 只来自 `spring-configuration-metadata.json`
    Metadata,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringConfigUseSite {
    pub location: Location,
    pub kind: SpringConfigUseKind,
    /// `SmsService.apiKey` 这样的类名 + 成员名
    pub label: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpringConfigDefinition {
    pub location: Location,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

/// `java-analyzer/springConfigAssociationsChanged`：服务器应用了 Java、构建或配置文件的修改、
/// 或导入完成后发出，客户端重新请求可见文件的关联，免得行侧标记过期。只发给在
/// `capabilities.experimental` 里声明了它的客户端。
pub enum SpringConfigAssociationsChanged {}

impl lsp_types::notification::Notification for SpringConfigAssociationsChanged {
    type Params = serde_json::Value;
    const METHOD: &'static str = "java-analyzer/springConfigAssociationsChanged";
}
