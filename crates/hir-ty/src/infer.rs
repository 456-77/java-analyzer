//! 方法体级别的推断：名字解析 + 表达式类型。
//!
//! 推断直接在语法树上进行，结果按节点的文本范围索引。一个"体"（[`BodyId`]）是一个方法、
//! 构造器、字段初始化式或初始化块；匿名类和局部类的成员在所属的体里就地推断。
//!
//! 每个体是一个独立的惰性查询：只有被请求到的体才会计算；别的文件的体只依赖签名级查询，
//! 所以在某个方法体里编辑不会让其它文件的推断结果失效。
//!
//! 同一个文件里也一样：推断在从体的语法子树单独取出来的树上进行（[`BodySource`]），结果按
//! 相对于子树起点的范围存放，只依赖这棵子树和签名。别的体里的编辑、让这个体挪动位置的编辑
//! 都不会让它重新推断；对外的 [`InferenceResult`] 在查询时把范围换算到文件里的当前位置。

mod expr;
mod pattern_scope;

use std::sync::Arc;

use base_db::{Db, SourceFile};
use hir_def::{
    class_data, class_decl_file, class_header, file_scope, local_class_owner, lower_type,
    source_map, ClassId, ClassKind, DeclIdx, FieldId, FileScope, MethodId, Name, Platform,
    TypeParamId, TypeScope,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smol_str::SmolStr;
use syntax::{
    ast::{self, AstNode},
    GreenNode, SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use crate::{
    lower::{class_supertypes, field_ty, lower_type_ref, method_sig, this_ty},
    members::MethodCandidate,
    subtype::{find_super, is_assignable, is_subtype, lub},
    ty::Ty,
};

/// 类型里有没有通配符（任何深度）。
fn contains_wildcard(ty: &Ty) -> bool {
    match ty {
        Ty::Wildcard(_) => true,
        Ty::Class(_, args) | Ty::Intersection(args) => args.iter().any(contains_wildcard),
        Ty::Array(element) => contains_wildcard(element),
        _ => false,
    }
}

/// int 字面量（可以带一元负号）的值。
fn int_literal_value(expr: &ast::Expr) -> Option<i64> {
    match expr {
        ast::Expr::ParenExpr(it) => int_literal_value(&it.expr()?),
        ast::Expr::UnaryExpr(it) => {
            let op = it.op_token()?;
            match op.kind() {
                syntax::SyntaxKind::MINUS => int_literal_value(&it.operand()?).map(|v| -v),
                syntax::SyntaxKind::PLUS => int_literal_value(&it.operand()?),
                _ => None,
            }
        }
        ast::Expr::Literal(lit) => {
            let token = lit.token()?;
            if token.kind() != syntax::SyntaxKind::INT_LITERAL {
                return None;
            }
            let text: String = token.text().chars().filter(|c| *c != '_').collect();
            let lower = text.to_ascii_lowercase();
            // 十六进制 / 八进制 / 二进制字面量是 32 位的位模式（`0xFFFFFFFF` 是 -1）
            let radix_value = |digits: &str, radix: u32| {
                u32::from_str_radix(digits, radix)
                    .ok()
                    .map(|v| i64::from(v as i32))
            };
            if let Some(hex) = lower.strip_prefix("0x") {
                radix_value(hex, 16)
            } else if let Some(bin) = lower.strip_prefix("0b") {
                radix_value(bin, 2)
            } else if lower.len() > 1 && lower.starts_with('0') {
                radix_value(&lower[1..], 8)
            } else {
                lower.parse::<i64>().ok()
            }
        }
        _ => None,
    }
}

/// 整数字面量（十进制 / 十六进制 / 八进制 / 二进制，含 `L`/`l` 后缀）的值是否超出
/// `int` / `long` 能表示的范围（JLS 3.10.1）。
///
/// - 十进制 `int` 最大 2147483647，`long` 最大 9223372036854775807；唯一的例外是
///   2147483648 / 9223372036854775808 作为一元负号的**直接**操作数（`-2147483648`、
///   `-9223372036854775808L`，隔着括号的 `-(2147483648)` 不算）。
/// - 十六进制 / 八进制 / 二进制是 32 / 64 位的位模式，可以占满全部位（`0xFFFFFFFF`、
///   `0xFFFFFFFFFFFFFFFFL` 都合法），没有一元负号的例外。
/// - 下划线不改变数值。
fn int_literal_out_of_range(lit: &ast::Literal) -> bool {
    let Some(token) = lit.token() else {
        return false;
    };
    let long = match token.kind() {
        SyntaxKind::INT_LITERAL => false,
        SyntaxKind::LONG_LITERAL => true,
        _ => return false,
    };
    let mut text: String = token.text().chars().filter(|c| *c != '_').collect();
    if long {
        text.pop(); // 去掉末尾的 L / l 后缀
    }
    let lower = text.to_ascii_lowercase();
    let (digits, radix) = if let Some(hex) = lower.strip_prefix("0x") {
        (hex, 16)
    } else if let Some(bin) = lower.strip_prefix("0b") {
        (bin, 2)
    } else if lower.len() > 1 && lower.starts_with('0') {
        (&lower[1..], 8)
    } else {
        (lower.as_str(), 10)
    };
    let value = match u128::from_str_radix(digits, radix) {
        Ok(value) => value,
        // 位数多到 u128 都放不下：一定是超出范围。数字本身不合法（比如八进制里的 8）
        // 由别的检查处理，这里不误报「太大」。
        Err(err) => return matches!(*err.kind(), std::num::IntErrorKind::PosOverflow),
    };
    let limit: u128 = match (long, radix) {
        (false, 10) => 1 << 31,
        (true, 10) => 1 << 63,
        (false, _) => u128::from(u32::MAX),
        (true, _) => u128::from(u64::MAX),
    };
    if radix == 10 {
        // 十进制恰好等于 2^31 / 2^63 时，只有作为一元负号的直接操作数才合法
        value > limit || (value == limit && !is_unary_minus_operand(lit))
    } else {
        value > limit
    }
}

/// 字面量是不是一元负号的直接操作数（`-(2147483648)` 隔着括号不算，一元加号 / 按位取反
/// 也不算）。
fn is_unary_minus_operand(lit: &ast::Literal) -> bool {
    lit.syntax()
        .parent()
        .and_then(ast::UnaryExpr::cast)
        .is_some_and(|unary| {
            unary
                .op_token()
                .is_some_and(|op| op.kind() == SyntaxKind::MINUS)
        })
}

/// 模式里写的类型（`var` 也照写），用于记录模式个数不对的提示。
fn pattern_written_type(pattern: &ast::Pattern) -> String {
    let ty = match pattern {
        ast::Pattern::TypePattern(it) => it.ty(),
        ast::Pattern::RecordPattern(it) => it.ty(),
        ast::Pattern::UnnamedPattern(_) => None,
    };
    ty.map_or_else(|| "_".to_owned(), |t| t.syntax().text().to_string())
}

/// 常量值能否不丢失地收窄成 byte / short / char。
fn int_fits(value: i64, target: hir_def::PrimitiveType) -> bool {
    use hir_def::PrimitiveType as P;
    match target {
        P::Byte => (-128..=127).contains(&value),
        P::Short => (-32768..=32767).contains(&value),
        P::Char => (0..=65535).contains(&value),
        _ => true,
    }
}

/// 强制转换目标里的基本类型（只认 int 和更窄的整型，别的类型不求值）。
fn cast_primitive(ty: &ast::Type) -> Option<hir_def::PrimitiveType> {
    use hir_def::PrimitiveType as P;
    let ast::Type::PrimitiveType(prim) = ty else {
        return None;
    };
    match prim.keyword()?.kind() {
        SyntaxKind::BYTE_KW => Some(P::Byte),
        SyntaxKind::SHORT_KW => Some(P::Short),
        SyntaxKind::CHAR_KW => Some(P::Char),
        SyntaxKind::INT_KW => Some(P::Int),
        _ => None,
    }
}

/// `new Foo<A>(..)`：写明了类型实参（匿名类的父类型也算），既不是菱形 `new Foo<>()`。
fn has_explicit_type_args(new: &ast::NewExpr) -> bool {
    new.ty().is_some_and(|ty| {
        let text: String = ty.syntax().text().to_string().split_whitespace().collect();
        text.ends_with('>') && !text.ends_with("<>")
    })
}

/// 一段可以独立推断的代码。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum BodyId {
    Method(MethodId),
    /// 字段初始化式，或枚举常量的实参与类体
    Field(FieldId),
    /// 类里第 `idx` 个初始化块
    Initializer {
        class: ClassId,
        idx: u32,
    },
}

impl BodyId {
    pub fn class(self) -> ClassId {
        match self {
            BodyId::Method(m) => m.class,
            BodyId::Field(f) => f.class,
            BodyId::Initializer { class, .. } => class,
        }
    }
}

pub type LocalId = u32;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum LocalKind {
    Param,
    Local,
    LambdaParam,
    CatchParam,
    Pattern,
    Resource,
    ForeachVar,
    /// 匿名类 / 局部类里声明的字段
    LocalClassField,
    /// 匿名类 / 局部类里声明的方法；`ty` 是它的返回类型
    LocalClassMethod,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct LocalData {
    pub name: Name,
    pub ty: Ty,
    /// 声明处名字节点的范围
    pub decl_range: TextRange,
    pub kind: LocalKind,
}

/// 一个名字引用解析到了什么。
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Resolution {
    Local(LocalId),
    Field(FieldId),
    Method(MethodId),
    Class(ClassId),
    TypeParam(TypeParamId),
    Package(SmolStr),
    /// 数组的 `length`
    ArrayLength,
}

/// switch 表达式的一个结果：类型，以及能拿到时的结果表达式本身（求 int 常量用）。
#[derive(Clone, Debug)]
struct ResultTy {
    ty: Ty,
    expr: Option<ast::Expr>,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum InferDiagnosticKind {
    UnresolvedName {
        name: Name,
    },
    UnresolvedField {
        name: Name,
        receiver: String,
    },
    UnresolvedMethod {
        name: Name,
        receiver: Option<String>,
    },
    TypeMismatch {
        expected: String,
        actual: String,
    },
    /// 没有一个重载能接受这组实参
    ArgumentMismatch {
        name: Name,
        args: String,
    },
    /// 运算符不能用在这样的操作数上
    BadOperand {
        op: String,
        operands: String,
    },
    /// 同一个方法体里已经有同名的局部变量 / 形参
    DuplicateLocal {
        name: Name,
    },
    /// 有不止一个重载同样适用，谁也不比谁更具体
    AmbiguousCall {
        name: Name,
        /// 两个候选，形如 `Math.abs(int)`
        first: String,
        second: String,
    },
    /// 方法引用的写法和被引用的方法对不上（静态与实例的查找、类型实参），`reason` 已经翻译好
    InvalidMethodRef {
        reason: String,
    },
    /// 两条按需静态导入带进了不同的同名成员（JLS §6.5.5.1）
    AmbiguousImport {
        name: Name,
    },
    /// 简单名从不同的父类型继承来了同名字段（JLS §8.3、§6.5.5.1）
    AmbiguousField {
        name: Name,
    },
    /// lambda 的形参个数和目标函数式接口的方法对不上
    LambdaArity {
        target: String,
        expected: usize,
        found: usize,
    },
    /// 目标函数式接口的方法返回 void，lambda 体却是一个值（不是语句表达式，或 `return 值;`）
    LambdaReturnsValue {
        target: String,
    },
    /// 目标函数式接口的方法要返回值，lambda 的块体却没有 `return 值;`
    LambdaMissingValue {
        target: String,
        expected: String,
    },
    /// lambda 的目标类型不是函数式接口（类、没有抽象方法的接口、有多个抽象方法的接口）
    NotFunctionalInterface {
        target: String,
    },
    /// 显式写出的 lambda 形参类型和函数式方法的形参类型不兼容
    LambdaParameterMismatch {
        target: String,
        expected: String,
        found: String,
    },
    /// 函数式接口的抽象方法自己是泛型方法：不能作为 lambda / 方法引用的目标（JLS §15.27.3）
    GenericFunctionalMethod {
        target: String,
        method: String,
    },
    /// 交叉类型里同一个接口出现了不止一次（JLS §5.5.1）
    RepeatedInterface {
        name: String,
    },
    /// 在基本类型或 void 的值上访问成员（`x.foo()`、`voidCall().toString()`）
    PrimitiveDereference {
        ty: String,
        method: bool,
    },
    /// 对不是数组的值用下标（`s[0]`）
    NotAnArray {
        ty: String,
    },
    /// `var` 声明推不出类型（`var x;`、`var x = null;`）。`reason` 已经本地化
    CannotInferVar {
        name: Name,
        reason: String,
    },
    /// 增强 for 遍历的值既不是数组也不是 `Iterable`
    NotIterable {
        ty: String,
    },
    /// `synchronized` 的锁表达式是基本类型（`synchronized (1)`）
    PrimitiveLock {
        ty: String,
    },
    /// 整数（int / long）字面量的值超出该类型能表示的范围（JLS 3.10.1）
    IntegerLiteralOutOfRange,
    /// `B.this` 的 `B` 不是当前类的词法外层类（JLS 15.8.4）
    NotAnEnclosingClass {
        name: Name,
    },
    /// `I.super.s()`：静态接口方法不能通过 super 调用（JLS 15.12.1）
    StaticMethodViaSuper {
        name: Name,
        qualifier: Name,
    },
    /// `i.s()`：接口里的静态方法只能通过类型名调用（JLS 15.12.1、9.4.1）
    StaticMethodViaInstance {
        name: Name,
    },
    /// 限定符的类型里没有要创建的成员类（`a.new I()`，但 `A` 里没有 `I`）
    MissingMemberType {
        name: Name,
        outer: String,
    },
    /// 交叉类型里非首位组件是类（JLS 4.4 / 15.16：其余组件必须是接口）
    InterfaceExpected,
    /// `instanceof` 的测试类型是类型变量（`x instanceof T`）
    InstanceofTypeParam {
        ty: String,
    },
    /// `instanceof` 的类型模式需要未经检查的转换（`Object o; o instanceof List<String> l`）
    InstanceofPatternUnchecked {
        from: String,
        to: String,
    },
    /// `instanceof` 后面不是可具体化的类型（`o instanceof List<String>`）：运行时的类型擦除
    /// 之后没法检查（JLS §15.20.2）
    InstanceofUnchecked {
        from: String,
        to: String,
    },
    /// 记录模式的嵌套模式个数和记录的组件个数对不上
    RecordPatternArity {
        required: String,
        found: String,
    },
    /// 记录模式的类型不是记录类（`o instanceof String(s)`）
    RecordPatternNotRecord {
        ty: String,
    },
    /// `new T()`：用类型变量创建实例（JLS 15.9 要求类型是类类型）
    NewTypeVariable {
        ty: String,
    },
    /// `T.class`：在类型变量上取类字面量（JLS 15.8.2 要求是可具体化的类型）
    ClassLiteralTypeVariable {
        ty: String,
    },
    /// 参数化类型的类字面量（`List<String>.class`）
    ClassLiteralParameterized {
        ty: String,
    },
    /// 数组初始化器嵌套在元素不是数组的初始化器里（`int[] a = {{1}}`）
    InvalidArrayInitializer {
        ty: String,
    },
    /// 方法引用的两个候选同样适用，谁也不比谁更具体（`Character::toString`：静态的
    /// `toString(char)` 和实例的 `toString()`）
    AmbiguousMethodRef {
        name: Name,
        /// 两个候选，形如 `Character.toString(char)`
        first: String,
        second: String,
    },
    /// 绑定查找（`expr::m`、`super::m`）引用静态方法：静态方法没有接收者（JLS 15.13.1）
    StaticMethodInBoundLookup {
        name: Name,
        method: String,
    },
    /// 方法引用指向当前代码访问不到的成员
    InaccessibleMethodRef {
        name: Name,
        class: String,
    },
    /// 泛型方法调用的类型参数只能由 lambda / 方法引用的形参类型推断，又没有函数式接口上界
    CannotInferTypeVars {
        name: Name,
        vars: String,
    },
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct InferDiagnostic {
    pub range: TextRange,
    pub kind: InferDiagnosticKind,
}

/// 一次调用的重载信息，供签名帮助使用。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CallInfo {
    pub candidates: Vec<MethodCandidate>,
    pub chosen: Option<MethodId>,
    /// 选中的方法在这次调用里抛出的异常：接收者和推断出的类型实参已经代换进去，
    /// 还没定下来的类型参数原样保留。调用不可用或有歧义、确定不了时为 `None`。
    pub throws: Option<Vec<Ty>>,
}

/// 一个体的推断结果，范围都相对于推断时用的子树（见 [`BodySource`]）：体之外的编辑
/// （包括让体整体挪动位置的编辑）不会改变它。
#[derive(Default, PartialEq, Eq, Debug)]
pub(crate) struct BodyInference {
    /// 表达式节点范围 → 类型
    expr_types: FxHashMap<TextRange, Ty>,
    /// 名字引用（`NAME_REF`）范围 → 解析结果。
    /// 显式构造器调用 `this(...)` / `super(...)` 以 `this` / `super` 表达式的范围为键。
    resolutions: FxHashMap<TextRange, Resolution>,
    locals: Vec<LocalData>,
    /// 声明处名字节点范围 → 局部变量
    local_decls: FxHashMap<TextRange, LocalId>,
    /// 实参列表（`ARG_LIST`）范围 → 调用信息
    calls: FxHashMap<TextRange, CallInfo>,
    diagnostics: Vec<InferDiagnostic>,
}

impl BodyInference {
    pub(crate) fn type_of(&self, expr_range: TextRange) -> Option<&Ty> {
        self.expr_types.get(&expr_range)
    }

    pub(crate) fn resolution(&self, name_range: TextRange) -> Option<&Resolution> {
        self.resolutions.get(&name_range)
    }
}

/// 一个体的推断结果，范围是文件里的绝对位置。
///
/// 内部共享按相对位置存放的 [`BodyInference`]，查询时再换算：体前面的编辑只让偏移变化，
/// 不需要重新推断。
#[derive(Default, PartialEq, Eq, Debug)]
pub struct InferenceResult {
    /// 推断用的子树在文件里的起点
    offset: TextSize,
    data: Arc<BodyInference>,
    /// 换算成绝对位置的局部变量和诊断
    locals: Vec<LocalData>,
    diagnostics: Vec<InferDiagnostic>,
}

impl InferenceResult {
    pub(crate) fn new(data: Arc<BodyInference>, offset: TextSize) -> InferenceResult {
        let locals = data
            .locals
            .iter()
            .map(|local| LocalData {
                decl_range: local.decl_range + offset,
                ..local.clone()
            })
            .collect();
        let diagnostics = data
            .diagnostics
            .iter()
            .map(|diag| InferDiagnostic {
                range: diag.range + offset,
                kind: diag.kind.clone(),
            })
            .collect();
        InferenceResult {
            offset,
            data,
            locals,
            diagnostics,
        }
    }

    /// 文件里的范围 → 推断时的相对范围。
    fn relative(&self, range: TextRange) -> Option<TextRange> {
        range.checked_sub(self.offset)
    }

    pub fn type_of(&self, expr_range: TextRange) -> Option<&Ty> {
        self.data.expr_types.get(&self.relative(expr_range)?)
    }

    pub fn resolution(&self, name_range: TextRange) -> Option<&Resolution> {
        self.data.resolutions.get(&self.relative(name_range)?)
    }

    pub fn local(&self, id: LocalId) -> &LocalData {
        &self.locals[id as usize]
    }

    pub fn locals(&self) -> &[LocalData] {
        &self.locals
    }

    pub fn local_at_decl(&self, name_range: TextRange) -> Option<LocalId> {
        self.data
            .local_decls
            .get(&self.relative(name_range)?)
            .copied()
    }

    pub fn call_info(&self, arg_list_range: TextRange) -> Option<&CallInfo> {
        self.data.calls.get(&self.relative(arg_list_range)?)
    }

    pub fn diagnostics(&self) -> &[InferDiagnostic] {
        &self.diagnostics
    }

    pub fn expr_types(&self) -> impl Iterator<Item = (TextRange, &Ty)> {
        let offset = self.offset;
        self.data
            .expr_types
            .iter()
            .map(move |(range, ty)| (*range + offset, ty))
    }

    pub fn resolutions(&self) -> impl Iterator<Item = (TextRange, &Resolution)> {
        let offset = self.offset;
        self.data
            .resolutions
            .iter()
            .map(move |(range, res)| (*range + offset, res))
    }
}

/// 体对应的语法节点（方法 / 构造器声明、变量声明符、枚举常量或初始化块）。
pub fn body_syntax(db: &dyn Db, body: BodyId) -> Option<(SourceFile, SyntaxNode)> {
    let class = body.class();
    // 工作区源码，或者依赖库的类对应的、已经打开的库源码文件
    let file = class_decl_file(db, class)?;
    let data = class_data(db, class)?;
    let root = base_db::parse(db, file).syntax_node();
    let map = source_map(db, file);
    let node = match body {
        BodyId::Method(m) => map.to_node(data.methods.get(m.idx as usize)?.decl?, &root)?,
        BodyId::Field(f) => map.to_node(data.fields.get(f.idx as usize)?.decl?, &root)?,
        BodyId::Initializer { idx, .. } => {
            let class_node = map.to_node(data.decl?, &root)?;
            let decl = ast::TypeDecl::cast(class_node)?;
            decl.body()?
                .members()
                .filter_map(|m| match m {
                    ast::Member::InitializerBlock(it) => Some(it),
                    _ => None,
                })
                .nth(idx as usize)?
                .syntax()
                .clone()
        }
    };
    Some((file, node))
}

/// 推断一个体时用的子树的根：一般就是体自己的节点。记录的紧凑构造器的形参是记录的组件，
/// 写在构造器之外，用整个记录声明。
pub(crate) fn body_anchor(node: &SyntaxNode) -> SyntaxNode {
    let compact_ctor =
        ast::ConstructorDecl::cast(node.clone()).is_some_and(|ctor| ctor.param_list().is_none());
    if compact_ctor {
        if let Some(record) = node.ancestors().skip(1).find_map(ast::TypeDecl::cast) {
            return record.syntax().clone();
        }
    }
    node.clone()
}

/// 推断一个体所需的全部语法，和体在文件里的位置无关。
///
/// 每次编辑所在文件后都会重新计算（很便宜），但只要体自己的文本没变，结果就和上次相等，
/// salsa 因此不会重新执行依赖它的推断。
#[derive(Eq, Debug)]
struct BodySource {
    file: SourceFile,
    /// 推断用的子树（见 [`body_anchor`]），位置从 0 开始
    green: GreenNode,
    /// 体的节点在子树里的种类和范围
    body: (SyntaxKind, TextRange),
    /// 子树里的声明（局部类、匿名类体和它们的成员）：（种类，相对范围，声明下标）
    decls: Vec<(SyntaxKind, TextRange, DeclIdx)>,
}

impl PartialEq for BodySource {
    fn eq(&self, other: &Self) -> bool {
        self.file == other.file
            && self.body == other.body
            && self.decls == other.decls
            && syntax::green_eq(&self.green, &other.green)
    }
}

impl BodySource {
    fn root(&self) -> SyntaxNode {
        SyntaxNode::new_root(self.green.clone())
    }

    fn body_node(&self, root: &SyntaxNode) -> Option<SyntaxNode> {
        let (kind, range) = self.body;
        if root.kind() == kind && root.text_range() == range {
            return Some(root.clone());
        }
        root.descendants()
            .find(|n| n.kind() == kind && n.text_range() == range)
    }

    /// 子树里某个声明节点的声明下标。
    fn decl_idx(&self, node: &SyntaxNode) -> Option<DeclIdx> {
        let (kind, range) = (node.kind(), node.text_range());
        self.decls
            .iter()
            .find(|(k, r, _)| *k == kind && *r == range)
            .map(|(_, _, idx)| *idx)
    }

    /// 子树里的位置对应的声明下标界限（不含）：局部类只在声明之后可见。
    fn decl_limit(&self, offset: TextSize) -> DeclIdx {
        let first = self
            .decls
            .partition_point(|(_, range, _)| range.start() <= offset);
        match self.decls.get(first) {
            Some((_, _, idx)) => *idx,
            // 没有更靠后的声明：子树里的声明都可见，子树之外的都不可见
            None => self
                .decls
                .last()
                .map_or(DeclIdx::MAX, |(_, _, idx)| idx + 1),
        }
    }
}

#[salsa::tracked]
fn body_source(db: &dyn Db, _ws: base_db::Workspace, body: BodyId) -> Option<Arc<BodySource>> {
    let (file, node) = body_syntax(db, body)?;
    let anchor = body_anchor(&node);
    let offset = anchor.text_range().start();
    let decls = source_map(db, file)
        .decls_in(anchor.text_range())
        .map(|(idx, ptr)| (ptr.kind(), ptr.text_range() - offset, idx))
        .collect();
    Some(Arc::new(BodySource {
        file,
        green: anchor.green().into_owned(),
        body: (node.kind(), node.text_range() - offset),
        decls,
    }))
}

/// 体的推断结果。
pub fn infer(db: &dyn Db, body: BodyId) -> Arc<InferenceResult> {
    infer_located(db, base_db::workspace(db), body)
}

/// 把按相对位置存放的推断结果放到体在文件里的当前位置上。文件每次编辑后都会重新执行，
/// 但只是换算位置，不重新推断。
#[salsa::tracked]
fn infer_located(db: &dyn Db, ws: base_db::Workspace, body: BodyId) -> Arc<InferenceResult> {
    let data = infer_tracked(db, ws, body);
    let offset = body_syntax(db, body)
        .map(|(_, node)| body_anchor(&node).text_range().start())
        .unwrap_or_default();
    Arc::new(InferenceResult::new(data, offset))
}

// salsa 的追踪函数要求第一个参数是 salsa 结构体；键是普通值时借工作区单例占位，
// 多参数的追踪函数会自动把参数驻留。
//
// 只依赖体自己的语法（[`body_source`]）和签名级的查询：别的体、别的文件里的编辑，
// 以及让这个体挪动位置的编辑，都不会让它重新执行。
#[salsa::tracked]
pub(crate) fn infer_tracked(
    db: &dyn Db,
    ws: base_db::Workspace,
    body: BodyId,
) -> Arc<BodyInference> {
    let Some(source) = body_source(db, ws, body) else {
        return Arc::default();
    };
    let root = source.root();
    let Some(node) = source.body_node(&root) else {
        return Arc::default();
    };
    let mut cx = InferCtx::new(db, &source, body);
    cx.infer_body(body, &node);
    cx.drop_enum_label_diagnostics(&node);
    Arc::new(cx.result)
}

/// 注解元素值 `value` 的推断。注解不在任何体里：按 `class` 里的一个表达式推断。
pub fn infer_annotation_value(
    db: &dyn Db,
    file: SourceFile,
    class: ClassId,
    value: &ast::Expr,
) -> InferenceResult {
    let node = value.syntax();
    let offset = node.text_range().start();
    let source = BodySource {
        file,
        green: node.green().into_owned(),
        body: (node.kind(), node.text_range() - offset),
        decls: Vec::new(),
    };
    let Some(value) = ast::Expr::cast(source.root()) else {
        return InferenceResult::default();
    };
    // 没有对应的体：推断只用到它所在的类
    let mut cx = InferCtx::new(db, &source, BodyId::Initializer { class, idx: 0 });
    cx.infer_expr(&value, None);
    InferenceResult::new(Arc::new(cx.result), offset)
}

/// 一层"当前类"。最外层是体所属的具名类，匿名类 / 局部类的类体各压一层。
struct Frame {
    /// 有 `ClassId` 的类（具名类、局部类、登记过的匿名类）是它自己的类型；
    /// 没有登记成类的匿名类（菱形、`outer.new Inner() { ... }`）是它的父类型
    this_ty: Ty,
    /// 没有登记成类的匿名类：它自己声明的成员登记为局部符号
    anonymous: bool,
    /// 进入这一层之前的类型作用域
    saved_scope: TypeScope,
}

pub(crate) struct InferCtx<'a> {
    db: &'a dyn Db,
    /// 体的语法（相对位置）和其中的声明
    source: &'a BodySource,
    /// 文件的 import 等
    file_scope: FileScope,
    scope: TypeScope,
    /// 这个体所在文件的平台：体里的 JDK 名字在这里解析
    platform: Platform,
    class: ClassId,
    frames: Vec<Frame>,
    scopes: Vec<FxHashMap<Name, LocalId>>,
    /// 每一层帧开始时 `scopes` 的深度：匿名类 / 局部类的类体可以重新声明外层的局部变量
    frame_scope_base: Vec<usize>,
    /// 下一次重载决议失败时可以报"实参不匹配"的方法名（由调用方在确认候选完整之后设置）
    pub(crate) report_inapplicable: Option<Name>,
    /// 下一次重载决议失败时可以报"实参不匹配"的方法名：比 [`Self::report_inapplicable`]
    /// 宽松，Lombok 注解不影响（选中的是 Lombok 生成的方法时另外跳过）
    pub(crate) report_argument_mismatch: Option<Name>,
    /// 下一次 `finish_call` 的构造器候选里访问得到的那些（由 `infer_constructor_call` 设置）
    pub(crate) accessible_ctors: Option<Vec<crate::members::MethodCandidate>>,
    /// 当前函数体（方法或 lambda）里各 `return` 的类型
    return_tys: Vec<Vec<Ty>>,
    /// 当前函数体期望的返回类型
    ret_expected: Vec<Option<Ty>>,
    /// 当前 switch 表达式各分支的结果
    yield_tys: Vec<Vec<ResultTy>>,
    /// 是否抑制"无法解析"类诊断（没有 JDK 时什么都解析不了）。Lombok 不再按文件整体抑制：
    /// 成员查找看接收者所属的类是否带 Lombok 注解（见 `hierarchy_is_reliable`）。
    suppress_unresolved: bool,
    /// 当前类或外层类带了 Lombok 的 `@ExtensionMethod`：它给任意接收者类型加方法，
    /// 成员查找不完整。
    extension_methods: bool,
    /// 没有 JDK：连不带限定的简单名也不报"无法解析"（见 `can_report_unqualified`）
    no_jdk: bool,
    /// 体里声明的局部类 / 记录 / 接口 / 枚举的名字，以及在体里的最早声明位置：
    /// 只有在这个位置之后名字才在作用域里。
    local_type_names: FxHashMap<Name, TextSize>,
    /// `instanceof` 模式变量的作用域
    pattern_scopes: pattern_scope::PatternScopes,
    /// 类型来自推断、可能不准的局部变量（`var`、隐式类型的 lambda 形参、`var` 模式等），
    /// 不拿它们的类型对参数化类型下结论
    uncertain_locals: FxHashSet<LocalId>,
    /// 当前检查的目标类型本身可能不准（比如赋值的左边是 `var` 变量）
    pub(crate) target_uncertain: bool,
    /// 下一次 `finish_call` 的接收者（由调用方在推断实参之前设置）
    pub(crate) call_receiver: CallReceiver,
    /// 下一个推断的 lambda 的隐式形参类型可靠（目标函数式接口的形参类型确定）
    pub(crate) lambda_params_certain: bool,
    /// 下一个推断的表达式的期望类型是声明出来的目标类型（见 `infer_method_call`）
    pub(crate) declared_target: bool,
    /// 没有目标类型的表达式（`var` 的初始值）：泛型调用里只能由目标确定的类型参数取上界
    pub(crate) no_target_expr: Option<TextRange>,
    /// 下一个菱形构造没有目标类型（见 `without_target`）
    pub(crate) standalone_new: bool,
    /// 当前嵌套在几层"带 lambda 的实参按目标类型重新推断"里
    pub(crate) retarget_depth: u32,
    /// Lombok 构造器的实参个数不对。单独放，体推断完才并进结果：推断的过程会看已有的诊断
    pub(crate) lombok_count_mismatches: Vec<InferDiagnostic>,
    result: BodyInference,
}

/// 一次调用的接收者，用来判断按接收者代换出来的形参类型是否可靠。
#[derive(Clone, Default)]
pub(crate) enum CallReceiver {
    /// 接收者的类型不确定
    #[default]
    Uncertain,
    /// 类型确定的接收者（或者构造器调用里写明的类型）
    Certain(Ty),
    /// 不带限定符的调用：接收者是某一层的 `this`
    Implicit,
}

impl<'a> InferCtx<'a> {
    fn new(db: &'a dyn Db, source: &'a BodySource, body: BodyId) -> InferCtx<'a> {
        let class = body.class();
        let scope = match body {
            BodyId::Method(m) => TypeScope::method(db, m),
            _ => TypeScope::class(db, class),
        };
        let platform = Platform::of_file(db, source.file);
        let no_jdk = Ty::object(db, platform).is_unknown();
        let file_scope = file_scope(db, source.file);
        InferCtx {
            db,
            source,
            file_scope,
            scope,
            platform,
            class,
            frames: vec![Frame {
                this_ty: this_ty(db, class),
                anonymous: false,
                saved_scope: scope,
            }],
            scopes: vec![FxHashMap::default()],
            frame_scope_base: vec![0],
            report_inapplicable: None,
            report_argument_mismatch: None,
            accessible_ctors: None,
            return_tys: Vec::new(),
            ret_expected: Vec::new(),
            yield_tys: Vec::new(),
            suppress_unresolved: no_jdk,
            extension_methods: expr::class_or_outer_has_lombok_annotation(
                db,
                class,
                Some("ExtensionMethod"),
            ),
            no_jdk,
            local_type_names: FxHashMap::default(),
            pattern_scopes: pattern_scope::PatternScopes::default(),
            uncertain_locals: FxHashSet::default(),
            target_uncertain: false,
            call_receiver: CallReceiver::Uncertain,
            lambda_params_certain: false,
            declared_target: false,
            no_target_expr: None,
            standalone_new: false,
            retarget_depth: 0,
            lombok_count_mismatches: Vec::new(),
            result: BodyInference::default(),
        }
    }

    fn infer_body(&mut self, body: BodyId, node: &SyntaxNode) {
        self.local_type_names = node
            .descendants()
            .filter(|n| *n != *node)
            .filter_map(ast::TypeDecl::cast)
            .filter_map(|decl| {
                let name = decl.name()?;
                Some((name.text(), decl.syntax().text_range().start()))
            })
            .fold(FxHashMap::default(), |mut map, (name, start)| {
                map.entry(name)
                    .and_modify(|earliest: &mut TextSize| *earliest = (*earliest).min(start))
                    .or_insert(start);
                map
            });
        self.pattern_scopes = pattern_scope::pattern_scopes(node);
        match body {
            BodyId::Method(method) => {
                let sig = method_sig(self.db, method);
                if let Some(decl) = ast::MethodDecl::cast(node.clone()) {
                    self.declare_params(decl.param_list(), &sig.params);
                    self.ret_expected.push(Some(sig.ret.clone()));
                    if let Some(block) = decl.body() {
                        self.infer_block(&block);
                    }
                    if let Some(default) = decl.default_value().and_then(|d| d.expr()) {
                        self.infer_expr(&default, Some(&sig.ret));
                    }
                    self.ret_expected.pop();
                } else if let Some(decl) = ast::ConstructorDecl::cast(node.clone()) {
                    match decl.param_list() {
                        Some(list) => self.declare_params(Some(list), &sig.params),
                        // 记录的紧凑构造器：形参是记录的全部组件
                        None => {
                            let components = decl
                                .syntax()
                                .ancestors()
                                .find_map(ast::TypeDecl::cast)
                                .and_then(|class| class.record_components());
                            self.declare_params(components, &sig.params);
                        }
                    }
                    self.ret_expected.push(Some(Ty::Void));
                    if let Some(block) = decl.body() {
                        self.infer_block(&block);
                    }
                    self.ret_expected.pop();
                }
            }
            BodyId::Field(field) => {
                let ty = field_ty(self.db, field);
                if let Some(declarator) = ast::VariableDeclarator::cast(node.clone()) {
                    if let Some(init) = declarator.initializer() {
                        self.declared_target = true;
                        let actual = self.infer_expr(&init, Some(&ty));
                        self.check_assignable(init.syntax().text_range(), &actual, &ty, &init);
                    }
                } else if let Some(constant) = ast::EnumConstant::cast(node.clone()) {
                    let class_ty = Ty::class(field.class);
                    if let Some(args) = constant.arg_list() {
                        let key = constant.name().map(|n| n.syntax().text_range());
                        self.infer_constructor_call(
                            field.class,
                            &class_ty,
                            false,
                            &args,
                            None,
                            key,
                            false,
                        );
                    }
                    if let Some(body) = constant.body() {
                        self.infer_class_body(&body, class_ty);
                    }
                }
            }
            BodyId::Initializer { .. } => {
                if let Some(block) =
                    ast::InitializerBlock::cast(node.clone()).and_then(|b| b.body())
                {
                    self.ret_expected.push(None);
                    self.infer_block(&block);
                    self.ret_expected.pop();
                }
            }
        }
        self.result
            .diagnostics
            .append(&mut self.lombok_count_mismatches);
    }

    // ---- 作用域与局部变量 ----

    fn push_scope(&mut self) {
        self.scopes.push(FxHashMap::default());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn declare(&mut self, name: &ast::Name, ty: Ty, kind: LocalKind) -> LocalId {
        let text = name.text();
        let decl_range = name.syntax().text_range();
        // 方法和变量是两个名字空间：方法以 `名字()` 为键，
        // 这样同名的字段和方法（`boolean hasNext; boolean hasNext()`）互不覆盖
        let scope_key = |name: Name| {
            if kind == LocalKind::LocalClassMethod {
                Name::from(format!("{name}()"))
            } else {
                name
            }
        };
        // 实参带 lambda 等表达式在目标类型下重推时，会再次声明同一个语法位置：
        // 原地更新并复用原有 LocalId，避免在 locals 里留下没有引用的孤儿条目
        if let Some(&existing) = self.result.local_decls.get(&decl_range) {
            self.result.locals[existing as usize] = LocalData {
                name: text.clone(),
                ty,
                decl_range,
                kind,
            };
            self.uncertain_locals.remove(&existing);
            if let Some(scope) = self.scopes.last_mut() {
                scope.insert(scope_key(text), existing);
            }
            return existing;
        }
        let id = self.result.locals.len() as LocalId;
        // 局部变量不能遮蔽同一个方法体里的另一个局部变量或形参（JLS §6.4）。
        // 模式变量也是局部变量（JLS §6.3、§14.30），但它的作用域取决于控制流：
        // 只在真正可见时才和别的声明算重名。
        let declares_variable = matches!(
            kind,
            LocalKind::Local
                | LocalKind::LambdaParam
                | LocalKind::CatchParam
                | LocalKind::ForeachVar
                | LocalKind::Resource
                | LocalKind::Pattern
        );
        if declares_variable && text != "_" {
            let offset = decl_range.start();
            let base = self.frame_scope_base.last().copied().unwrap_or(0);
            let clash = self.scopes[base.min(self.scopes.len())..]
                .iter()
                .rev()
                .filter_map(|scope| scope.get(text.as_str()).copied())
                .find(|&existing| {
                    let data = &self.result.locals[existing as usize];
                    // 模式变量只在它的流作用域里可见：`if (o instanceof String s) { }`
                    // 之后的 else 分支里可以再声明 `s`。
                    if data.kind == LocalKind::Pattern
                        && !pattern_scope::in_scope(&self.pattern_scopes, data.decl_range, offset)
                    {
                        return false;
                    }
                    match data.kind {
                        LocalKind::Param
                        | LocalKind::Local
                        | LocalKind::LambdaParam
                        | LocalKind::CatchParam
                        | LocalKind::ForeachVar
                        | LocalKind::Resource => true,
                        // 同一个条件里的两个模式变量重名由 `pattern_rules` 报（它懂匹配绑定）
                        LocalKind::Pattern => kind != LocalKind::Pattern,
                        LocalKind::LocalClassField | LocalKind::LocalClassMethod => false,
                    }
                })
                .is_some();
            if clash {
                self.diagnostic(
                    decl_range,
                    InferDiagnosticKind::DuplicateLocal { name: text.clone() },
                );
            }
        }
        self.result.locals.push(LocalData {
            name: text.clone(),
            ty,
            decl_range,
            kind,
        });
        self.result.local_decls.insert(decl_range, id);
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(scope_key(text), id);
        }
        id
    }

    /// 匿名类 / 局部类自己声明的方法。
    fn lookup_local_method(&self, name: &str) -> Option<LocalId> {
        self.lookup_local(&format!("{name}()"))
    }

    /// 偏移 `offset` 处的引用在 `scopes[lo..hi]` 里看得到的局部符号：跳过作用域不覆盖这里的
    /// 模式变量。
    fn lookup_local_in(
        &self,
        lo: usize,
        hi: usize,
        name: &str,
        offset: TextSize,
    ) -> Option<LocalId> {
        let hi = hi.min(self.scopes.len());
        self.scopes[lo.min(hi)..hi]
            .iter()
            .rev()
            .filter_map(|scope| scope.get(name).copied())
            .find(|&local| {
                let data = &self.result.locals[local as usize];
                data.kind != LocalKind::Pattern
                    || pattern_scope::in_scope(&self.pattern_scopes, data.decl_range, offset)
            })
    }

    fn lookup_local(&self, name: &str) -> Option<LocalId> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
    }

    fn declare_params(&mut self, list: Option<ast::ParamList>, tys: &[Ty]) {
        let Some(list) = list else { return };
        let named = list.params().filter_map(|p| p.name());
        for (i, name) in named.enumerate() {
            let ty = tys.get(i).cloned().unwrap_or(Ty::Unknown);
            self.declare(&name, ty, LocalKind::Param);
        }
    }

    // ---- 类型 ----

    fn lower_ty(&self, ty: &ast::Type) -> Ty {
        // 子树里的位置换成声明下标界限，才能和局部类的声明下标比较
        self.lower_ref_at(
            &lower_type(ty),
            Some(self.source.decl_limit(ty.syntax().text_range().start())),
        )
    }

    /// 局部变量的类型要从初值推断：`var`，或者 Lombok 的 `val` / `var`（`lombok.val` 相当于 `final var`）。
    fn is_inferred_local_type(&self, ty: &ast::Type) -> bool {
        let type_ref = lower_type(ty);
        if type_ref.is_var() {
            return true;
        }
        let hir_def::TypeRef::Path(segments) = &type_ref else {
            return false;
        };
        if !matches!(
            segments.last().map(|s| s.name.as_str()),
            Some("val" | "var")
        ) {
            return false;
        }
        matches!(self.lower_ref(&type_ref), Ty::Class(class, _)
            if matches!(class.binary_name(self.db).as_str(), "lombok/val" | "lombok/var"))
    }

    fn lower_ref(&self, type_ref: &hir_def::TypeRef) -> Ty {
        self.lower_ref_at(type_ref, None)
    }

    fn lower_ref_at(&self, type_ref: &hir_def::TypeRef, limit: Option<DeclIdx>) -> Ty {
        // 匿名类 / 局部类的类体里，简单名可以指向从父类型继承来的成员类型
        if self.frames.len() > 1 {
            if let hir_def::TypeRef::Path(segments) = type_ref {
                if let [segment] = segments.as_slice() {
                    let inherited = self
                        .frames
                        .iter()
                        .skip(1)
                        .rev()
                        .find_map(|frame| match &frame.this_ty {
                            Ty::Class(class, _) => {
                                hir_def::member_type(self.db, *class, &segment.name)
                                    .map(|member| (member, &frame.this_ty))
                            }
                            _ => None,
                        });
                    if let (Some((class, site)), true) = (inherited, segment.args.is_empty()) {
                        // 经由父类型继承来的内部类：外层实参来自把这一层看成声明它的类。
                        // 本类自己是泛型时这里是原始类型，不带外层实参
                        let own_generic = hir_def::class_header(self.db, class)
                            .is_some_and(|data| !data.type_params.is_empty());
                        let outer = (!own_generic)
                            .then(|| {
                                crate::lower::outer_args_via(self.db, self.platform, class, site)
                            })
                            .flatten();
                        return Ty::Class(class, outer.unwrap_or_default().into());
                    }
                }
            }
        }
        let mut scope = self.scope;
        if limit.is_some() {
            scope.decl_limit = limit;
        }
        lower_type_ref(self.db, &scope, type_ref)
    }

    fn this_ty(&self) -> Ty {
        self.frames
            .last()
            .map_or(Ty::Unknown, |f| f.this_ty.clone())
    }

    fn super_ty(&self) -> Ty {
        // 匿名类 / 枚举常量的类体：这一层记录的 `this` 类型就是它的父类型
        if self.frames.last().is_some_and(|f| f.anonymous) {
            return self.this_ty();
        }
        match self.this_ty() {
            Ty::Class(class, args) => {
                let subst = crate::ty::Subst::for_class(self.db, self.platform, class, &args);
                let first = class_supertypes(self.db, class).first().cloned();
                let is_superclass = |ty: &Ty| {
                    ty.as_class()
                        .and_then(|c| hir_def::class_header(self.db, c))
                        .is_some_and(|data| !data.is_interface())
                };
                match first {
                    Some(sup) if is_superclass(&sup) => sup.subst(&subst),
                    // 写了 `extends X` 但 X 解析不了（类路径缺了它）：父类不知道，不能当成 `Object`
                    _ if hir_def::class_header(self.db, class)
                        .is_some_and(|data| data.superclass.is_some() && !data.is_interface()) =>
                    {
                        Ty::Unknown
                    }
                    Some(sup) => sup.subst(&subst),
                    None => Ty::object(self.db, self.platform),
                }
            }
            _ => Ty::Unknown,
        }
    }

    /// `for (T x : iterable)` 里元素的类型。
    fn iterable_element(&self, iterable: &Ty) -> Ty {
        match iterable {
            Ty::Array(element) => (**element).clone(),
            Ty::Unknown => Ty::Unknown,
            _ => {
                let Some(iterable_class) =
                    hir_def::lookup_class(self.db, self.platform, "java/lang/Iterable")
                else {
                    return Ty::Unknown;
                };
                // 先做近似捕获：`ParameterList<?>`（`T extends Description`）的元素是 `Description`
                let captured = crate::ty::Subst::capture_receiver(self.db, self.platform, iterable);
                match find_super(self.db, self.platform, &captured, iterable_class) {
                    Some(found) => match found.type_args().first() {
                        Some(arg) => arg.upper_bound(self.db, self.platform),
                        // 原始类型的 Iterable：元素是 Object
                        None => Ty::object(self.db, self.platform),
                    },
                    None => Ty::Unknown,
                }
            }
        }
    }

    // ---- 诊断 ----

    fn diagnostic(&mut self, range: TextRange, kind: InferDiagnosticKind) {
        self.result
            .diagnostics
            .push(InferDiagnostic { range, kind });
    }

    /// "简单"类型：基本类型或非泛型类。类型检查只对两边都简单的情形下结论。
    pub(crate) fn is_simple_ty(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Primitive(_) => true,
            Ty::Class(class, args) => {
                args.is_empty()
                    && class_header(self.db, *class).is_some_and(|d| d.type_params.is_empty())
            }
            _ => false,
        }
    }

    /// 赋值检查里能下结论的类型：在 [`Self::is_simple_ty`] 的基础上，元素也满足的类型数组
    /// 也算（`int[]`、`String[]`）。数组的赋值规则是确定的（JLS §5.2），只有元素类型也确定
    /// 时才拿它下结论。
    fn is_definite_assign_ty(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Array(element) => self.is_definite_assign_ty(element),
            _ => self.is_simple_ty(ty),
        }
    }

    /// 推断条件表达式，类型确定不是 boolean 时报错。
    pub(crate) fn infer_condition(&mut self, cond: &ast::Expr) {
        let ty = self.infer_expr(cond, Some(&Ty::BOOLEAN));
        // 括号不改变表达式的类型（`if ((x = 1))`）
        let mut inner = cond.clone();
        while let ast::Expr::ParenExpr(paren) = &inner {
            match paren.expr() {
                Some(e) => inner = e,
                None => break,
            }
        }
        let definite = matches!(
            inner,
            ast::Expr::Literal(_)
                | ast::Expr::NameExpr(_)
                | ast::Expr::FieldAccess(_)
                | ast::Expr::MethodCall(_)
                | ast::Expr::NewExpr(_)
                | ast::Expr::BinaryExpr(_)
                | ast::Expr::AssignExpr(_)
        );
        if definite
            && self.is_simple_ty(&ty)
            && ty.unboxed(self.db) != Some(hir_def::PrimitiveType::Boolean)
        {
            self.diagnostic(
                cond.syntax().text_range(),
                InferDiagnosticKind::TypeMismatch {
                    expected: Ty::BOOLEAN.display(self.db),
                    actual: ty.display(self.db),
                },
            );
        }
    }

    /// 只在两边类型都完全确定、且都是"简单"类型（基本类型或非泛型类）时才报类型不匹配。
    #[inline(never)]
    fn check_assignable(&mut self, range: TextRange, from: &Ty, to: &Ty, expr: &ast::Expr) {
        // lambda 的"类型"就是目标类型，要检查的是它和目标函数式接口的形状、返回类型
        if let ast::Expr::LambdaExpr(lambda) = expr {
            self.check_lambda(lambda, to);
            return;
        }
        let mut inner = expr.clone();
        while let ast::Expr::ParenExpr(paren) = &inner {
            match paren.expr() {
                Some(e) => inner = e,
                None => return,
            }
        }
        if let ast::Expr::ConditionalExpr(cond) = &inner {
            self.check_conditional_assignable(range, cond, from, to);
            return;
        }
        // `int x = null;`：`null` 不能赋给基本类型。条件表达式的分支（`c ? null : 1`）除外，
        // 那里的规则和整个表达式的类型有关
        if matches!(from, Ty::Null) && to.is_primitive() {
            let in_conditional = inner
                .syntax()
                .ancestors()
                .skip(1)
                .find(|node| node.kind() != SyntaxKind::PAREN_EXPR)
                .is_some_and(|node| node.kind() == SyntaxKind::CONDITIONAL_EXPR);
            if !in_conditional {
                self.diagnostic(
                    inner.syntax().text_range(),
                    InferDiagnosticKind::TypeMismatch {
                        expected: to.display(self.db),
                        actual: from.display(self.db),
                    },
                );
            }
            return;
        }
        // `int x = voidMethod();`
        if matches!(from, Ty::Void)
            && matches!(expr, ast::Expr::MethodCall(_))
            && !to.contains_unknown()
            && !matches!(to, Ty::Void)
        {
            self.diagnostic(
                range,
                InferDiagnosticKind::TypeMismatch {
                    expected: to.display(self.db),
                    actual: from.display(self.db),
                },
            );
            return;
        }
        // `T t = 1;`、`return "x";`（返回类型是 `T`）：具体类型的值不是任何类型变量的子类型
        if let Ty::TypeParam(param) = to {
            let concrete = from.is_primitive()
                || self.is_definite_assign_ty(from)
                    && from
                        .as_class()
                        .is_some_and(|class| class.binary_name(self.db) != "java/lang/Object");
            let certain = concrete
                && !self.suppress_unresolved
                && self.type_param_in_scope(*param)
                && self.has_target_free_type(expr);
            if certain || self.generic_mismatch(from, to, expr) {
                self.diagnostic(
                    range,
                    InferDiagnosticKind::TypeMismatch {
                        expected: to.display(self.db),
                        actual: from.display(self.db),
                    },
                );
            }
            return;
        }
        // 数组类型没有类型实参：两边的类型都完全确定时，能否赋值直接由元素类型决定
        // （`int[]` 不能赋给 `int` 或 `String[]`，可以赋给 `Object`、`Object[]`、`Cloneable`）。
        // 泛型方法的结果也可能推成确定的数组类型（`<T> T[] id(T[])` 收 `int[]` 推出 `Integer[]`）。
        if matches!(from, Ty::Array(_)) || matches!(to, Ty::Array(_)) {
            let certain = !from.contains_unknown()
                && !to.contains_unknown()
                && !crate::method_resolution::mentions_type_param(from)
                && !crate::method_resolution::mentions_type_param(to)
                && !matches!(from, Ty::Wildcard(_))
                && !matches!(to, Ty::Wildcard(_))
                && self.ty_hierarchy_reliable(from)
                && self.ty_hierarchy_reliable(to);
            let impossible = matches!(from, Ty::Array(_)) && to.is_primitive()
                || from.is_primitive() && matches!(to, Ty::Array(_))
                || self.certainly_incompatible(from, to)
                // 原始类型的元素也好，数组元素的继承关系对不上就不能赋值
                // （`List[]` 不能赋给 `ArrayList[]`）
                || !is_assignable(self.db, self.platform, from, to);
            if certain && impossible {
                self.diagnostic(
                    range,
                    InferDiagnosticKind::TypeMismatch {
                        expected: to.display(self.db),
                        actual: from.display(self.db),
                    },
                );
                return;
            }
        }
        if !self.is_definite_assign_ty(from) || !self.is_definite_assign_ty(to) {
            // 带类型实参的类型只在 `new Foo<A>(..)`（写明了类型实参，不是菱形、不是匿名类）
            // 赋给已知的参数化类型时检查：这时两边都不依赖推断
            let explicit_new =
                matches!(expr, ast::Expr::NewExpr(new) if has_explicit_type_args(new));
            let known = |ty: &Ty| {
                matches!(ty, Ty::Class(..))
                    && !ty.contains_unknown()
                    && !crate::method_resolution::mentions_type_param(ty)
            };
            // 一边是非泛型类型（或基本类型）、另一边是已知的类类型时，能不能赋值只看擦除后的类
            // （非泛型类的超类型都是确定的）：`String s = names;`、`List<String> l = "x";`。
            // 值的类型必须是声明出来的，不能来自可能依赖目标类型的推断
            let declared = expr::has_declared_type(expr)
                || matches!(expr, ast::Expr::Literal(_) | ast::Expr::BinaryExpr(_))
                || self.is_non_generic_call(expr);
            let one_side_simple = (self.is_definite_assign_ty(from) && known(to))
                || (self.is_definite_assign_ty(to) && known(from));
            let certain = explicit_new && known(from) && known(to)
                || declared && one_side_simple
                // 原始 / 参数化类型也好，继承链对不上就一定不能赋值（`RC c = rp;`）
                || self.class_hierarchy_unrelated(from, to);
            if certain && !is_assignable(self.db, self.platform, from, to)
                || self.generic_mismatch(from, to, expr)
            {
                self.diagnostic(
                    range,
                    InferDiagnosticKind::TypeMismatch {
                        expected: to.display(self.db),
                        actual: from.display(self.db),
                    },
                );
                return;
            }
            // 结果类型完全已知、但来自带泛型方法的调用链（`stream().collect(toList())`）：
            // 目标类型可能通过调整链上的推断变量来兼容，只在确定没有共同的实例化时才报。
            // 推断时已经按目标类型报过冲突的（见 `target_conflict`）不再重复报
            let reported = self.result.diagnostics.iter().any(|d| {
                d.range == range && matches!(d.kind, InferDiagnosticKind::TypeMismatch { .. })
            });
            if matches!(inner, ast::Expr::MethodCall(_))
                && !self.target_uncertain
                && !reported
                && !self.type_is_certain(&inner)
                && self.certainly_unadaptable(from, to, &inner)
            {
                self.diagnostic(
                    range,
                    InferDiagnosticKind::TypeMismatch {
                        expected: to.display(self.db),
                        actual: from.display(self.db),
                    },
                );
            }
            return;
        }
        if is_assignable(self.db, self.platform, from, to) {
            return;
        }
        // 整型常量表达式可以隐式收窄到 byte / short / char（及其包装类），这里不做常量求值，直接放过
        let from_small_int = matches!(
            from.as_primitive(),
            Some(
                hir_def::PrimitiveType::Int
                    | hir_def::PrimitiveType::Short
                    | hir_def::PrimitiveType::Char
                    | hir_def::PrimitiveType::Byte
            )
        );
        let to_small_int = matches!(
            to.unboxed(self.db),
            Some(
                hir_def::PrimitiveType::Byte
                    | hir_def::PrimitiveType::Short
                    | hir_def::PrimitiveType::Char
            )
        );
        if from_small_int && to_small_int {
            // 只有常量表达式的值在范围内时才能这样收窄：常量表达式看值，其它表达式确定不是常量才报
            let lossy = !self.suppress_unresolved
                && match (self.int_constant_value(expr), to.unboxed(self.db)) {
                    (Some(value), Some(target)) => !int_fits(value, target),
                    // 方法调用的类型要确定（重载决议不影响返回类型）
                    _ => {
                        self.certainly_not_constant(expr)
                            && (!matches!(expr, ast::Expr::MethodCall(_))
                                || self.is_certain_call(expr))
                    }
                };
            if lossy {
                self.diagnostic(
                    range,
                    InferDiagnosticKind::TypeMismatch {
                        expected: to.display(self.db),
                        actual: from.display(self.db),
                    },
                );
            }
            return;
        }
        // lambda、方法引用、条件表达式等的类型取决于上下文，不在这里判断；
        // 括号不改变表达式的类型，看剥掉括号后的那个表达式。一元表达式（`~0`、`-1`）
        // 的类型也是独立确定的，同样能下结论。switch 表达式的结果类型由各分支独立
        // 推出（见 `infer_value_inner`），也要和赋值 / 返回 / 强转的目标比较。
        // `this` / `Outer.this` 的类型来自声明（JLS 15.8.3、15.8.4），和目标类型无关。
        if !matches!(
            inner,
            ast::Expr::Literal(_)
                | ast::Expr::NameExpr(_)
                | ast::Expr::FieldAccess(_)
                | ast::Expr::MethodCall(_)
                | ast::Expr::NewExpr(_)
                | ast::Expr::ArrayCreationExpr(_)
                | ast::Expr::BinaryExpr(_)
                | ast::Expr::UnaryExpr(_)
                | ast::Expr::CastExpr(_)
                | ast::Expr::ArrayAccess(_)
                | ast::Expr::ThisExpr(_)
                | ast::Expr::SuperExpr(_)
                | ast::Expr::SwitchExpr(_)
        ) {
            return;
        }
        self.diagnostic(
            range,
            InferDiagnosticKind::TypeMismatch {
                expected: to.display(self.db),
                actual: from.display(self.db),
            },
        );
    }

    /// 涉及参数化类型、类型变量或数组的赋值确定不兼容（`List<Object> xs = strings;`、
    /// `List<? extends Number> ns = strings;`、`String s = t;`）：值的类型不依赖推断，
    /// 两边都没有原始类型，按子类型和类型实参的包含关系判断。
    pub(crate) fn generic_mismatch(&self, from: &Ty, to: &Ty, expr: &ast::Expr) -> bool {
        if self.suppress_unresolved || self.target_uncertain || !self.type_is_certain(expr) {
            return false;
        }
        self.certainly_incompatible(from, to)
    }

    /// `from` 确定不能赋给 `to`（见 [`crate::subtype::Incompatibility`]）。类型变量只认当前
    /// 作用域里的，类的层次结构要可靠。
    pub(crate) fn certainly_incompatible(&self, from: &Ty, to: &Ty) -> bool {
        self.certainly_incompatible_inferring(from, to, &|_| None)
    }

    /// 同 [`Self::certainly_incompatible`]，`inferred` 见
    /// [`crate::subtype::Incompatibility::with_inferred`]。
    pub(crate) fn certainly_incompatible_inferring(
        &self,
        from: &Ty,
        to: &Ty,
        inferred: &dyn Fn(TypeParamId) -> Option<Vec<Ty>>,
    ) -> bool {
        let reliable = |class: ClassId| self.hierarchy_is_reliable(class);
        let in_scope = |param: TypeParamId| self.type_param_in_scope(param);
        crate::subtype::Incompatibility::new(self.db, self.platform, &reliable, &in_scope)
            .with_inferred(inferred)
            .not_assignable(from, to)
    }

    /// 两个类类型（可以带原始类型）的继承关系完全对不上：`from` 的父类型链里根本没有 `to`
    /// 这个类。未经检查的转换也只能在同一个类的不同实例化之间进行，所以这里可以下结论
    /// （`RC c = rp;`、`List l; ArrayList a = l;`）。层次结构必须可靠。
    fn class_hierarchy_unrelated(&self, from: &Ty, to: &Ty) -> bool {
        let (Ty::Class(from_class, _), Ty::Class(to_class, _)) = (from, to) else {
            return false;
        };
        if self.suppress_unresolved
            || from.contains_unknown()
            || to.contains_unknown()
            || crate::method_resolution::mentions_type_param(from)
            || crate::method_resolution::mentions_type_param(to)
            || !self.hierarchy_is_reliable(*from_class)
            || !self.hierarchy_is_reliable(*to_class)
        {
            return false;
        }
        crate::subtype::find_super_keeping_raw(
            self.db,
            self.platform,
            &Ty::class(*from_class),
            *to_class,
        )
        .is_none()
    }

    /// `from` 确定不能赋给 `to`，即使调用链上的泛型方法推断还可以调整类型实参：两边的类型
    /// 完全已知，并且某个不变位置的类型实参互不为子类型（`List<String>` 和 `List<Integer>`）。
    /// `List<String>` 和 `List<Object>` 不算：把推断变量定成 `Object` 就兼容了
    /// （`List<Object> x = strings.stream().collect(Collectors.toList())` javac 接受）。
    fn certainly_unadaptable(&self, from: &Ty, to: &Ty, expr: &ast::Expr) -> bool {
        let db = self.db;
        if self.suppress_unresolved
            || is_assignable(db, self.platform, from, to)
            || self.chain_involves_raw(expr)
        {
            return false;
        }
        let mention = crate::method_resolution::mentions_type_param;
        if from.contains_unknown()
            || to.contains_unknown()
            || contains_wildcard(from)
            || contains_wildcard(to)
            || mention(from)
            || mention(to)
        {
            return false;
        }
        let (Ty::Class(from_class, from_args), Ty::Class(to_class, to_args)) = (from, to) else {
            return false;
        };
        if !self.hierarchy_is_reliable(*from_class) || !self.hierarchy_is_reliable(*to_class) {
            return false;
        }
        let distinct = |a: &Ty, b: &Ty| {
            !is_subtype(db, self.platform, a, b) && !is_subtype(db, self.platform, b, a)
        };
        if from_class == to_class {
            return !from_args.is_empty()
                && from_args.len() == to_args.len()
                && from_args
                    .iter()
                    .zip(to_args.iter())
                    .any(|(a, b)| distinct(a, b));
        }
        // 不同的类：from 确实沿父类型链到达 to 时，才谈得上调整链上的类型实参；
        // 到不了就是确定不兼容
        let Some(lifted) =
            crate::subtype::find_super_keeping_raw(db, self.platform, from, *to_class)
        else {
            return true;
        };
        let lifted_args = lifted.type_args();
        !lifted_args.is_empty()
            && lifted_args.len() == to_args.len()
            && lifted_args
                .iter()
                .zip(to_args.iter())
                .any(|(a, b)| distinct(a, b))
    }

    /// 调用的接收者链上有没有原始类型。原始类型上的成员类型是擦除后的
    /// （`rawMap.entrySet()` 是 `Set<Entry<Object, Object>>`），实参可以靠未经检查的转换传进去，
    /// 不能拿来下"不兼容"的结论。
    fn chain_involves_raw(&self, expr: &ast::Expr) -> bool {
        let mut current = expr.clone();
        loop {
            let receiver = match &current {
                ast::Expr::ParenExpr(paren) => match paren.expr() {
                    Some(inner) => inner,
                    None => return false,
                },
                ast::Expr::MethodCall(call) => match call.receiver() {
                    Some(receiver) => receiver,
                    None => return false,
                },
                ast::Expr::FieldAccess(access) => match access.receiver() {
                    Some(receiver) => receiver,
                    None => return false,
                },
                _ => return false,
            };
            if self
                .result
                .type_of(receiver.syntax().text_range())
                .is_some_and(|ty| self.mentions_raw(ty))
            {
                return true;
            }
            current = receiver;
        }
    }

    /// 类型变量属于当前方法，或者当前类及其外层类（不是某个函数式接口等别处的类型参数）。
    fn type_param_in_scope(&self, param: TypeParamId) -> bool {
        match param.owner {
            hir_def::GenericOwner::Method(method) => self.scope.method == Some(method),
            hir_def::GenericOwner::Class(owner) => {
                // 局部类 / 匿名类的类体里从它自己开始往外找
                let mut class = self.scope.class.or(Some(self.class));
                while let Some(current) = class {
                    if current == owner {
                        return true;
                    }
                    class = self.outer_class(current);
                }
                false
            }
        }
    }

    /// 条件表达式赋给 `to`（JLS §15.25）：数值 / boolean 条件表达式是独立表达式，按合并后的
    /// 类型检查；引用条件表达式的两个分支各自要能赋给目标类型。
    fn check_conditional_assignable(
        &mut self,
        range: TextRange,
        cond: &ast::ConditionalExpr,
        merged: &Ty,
        to: &Ty,
    ) {
        use hir_def::PrimitiveType as P;
        let db = self.db;
        let (Some(then), Some(otherwise)) = (cond.then_expr(), cond.else_expr()) else {
            return;
        };
        let ty_of =
            |this: &Self, e: &ast::Expr| this.result.type_of(e.syntax().text_range()).cloned();
        let (Some(a), Some(b)) = (ty_of(self, &then), ty_of(self, &otherwise)) else {
            return;
        };
        let numeric = |ty: &Ty| ty.unboxed(db).is_some_and(|p| p.is_numeric());
        let boolean = |ty: &Ty| ty.unboxed(db) == Some(P::Boolean);
        let both_numeric = numeric(&a) && numeric(&b);
        if both_numeric || (boolean(&a) && boolean(&b)) {
            if !self.is_simple_ty(merged)
                || !self.is_simple_ty(to)
                || is_assignable(db, self.platform, merged, to)
            {
                return;
            }
            // 目标是 byte / short / char：一个分支是窄类型时，另一个分支可以是放得下的 int 常量；
            // 两个分支都是 int 时整个表达式是 int，只有它本身是常量表达式才能收窄
            // （`byte b = f ? 1 : 2` 在 f 不是常量时 javac 报错）
            if let Some(target) = to
                .unboxed(db)
                .filter(|p| matches!(p, P::Byte | P::Short | P::Char))
            {
                let compatible = |ty: &Ty, branch: &ast::Expr| {
                    is_assignable(db, self.platform, ty, to)
                        || (ty.unboxed(db) == Some(P::Int)
                            && self
                                .int_constant_value(branch)
                                .is_some_and(|value| int_fits(value, target)))
                };
                let is_int = |ty: &Ty| ty.unboxed(db) == Some(P::Int);
                let mismatch = if is_int(&a) && is_int(&b) {
                    self.type_is_certain(&then)
                        && self.type_is_certain(&otherwise)
                        && self.certainly_not_constant(&ast::Expr::ConditionalExpr(cond.clone()))
                } else {
                    !(compatible(&a, &then) && compatible(&b, &otherwise))
                };
                if mismatch {
                    self.diagnostic(
                        range,
                        InferDiagnosticKind::TypeMismatch {
                            expected: to.display(db),
                            actual: merged.display(db),
                        },
                    );
                }
                return;
            }
            // 整型常量可以收窄（`char c = f ? 'a' : 0` 的类型是 char），只对确定的情形下结论：
            // 目标类型不是数值，或者是基本类型而值是 long / float / double
            let report = match to.unboxed(db) {
                None | Some(P::Boolean) => true,
                // 包装类目标：赋值上下文不允许"拓宽 + 装箱"，上面已经确定不能赋值
                // （`Integer i = b ? 1 : 2L`、`Long l = b ? 1 : 2`）
                Some(_) if !to.is_primitive() => true,
                Some(_) => {
                    !both_numeric
                        || to.is_primitive()
                            && matches!(merged.as_primitive(), Some(P::Long | P::Float | P::Double))
                }
            };
            if report {
                self.diagnostic(
                    range,
                    InferDiagnosticKind::TypeMismatch {
                        expected: to.display(db),
                        actual: merged.display(db),
                    },
                );
            }
            return;
        }
        for (branch, ty) in [(then, a), (otherwise, b)] {
            self.check_assignable(branch.syntax().text_range(), &ty, to, &branch);
        }
    }

    /// 整型常量表达式（JLS §15.29）的值：只有整个表达式确定是 int 常量时才返回。
    /// 支持括号、一元 `+ - ~`、二元算术 / 位运算 / 移位、转换成 int 及更窄整型的强制转换、
    /// final 局部变量，以及 `static final` 常量字段。浮点、字符串拼接、条件表达式、方法调用
    /// 等一律放弃求值。
    fn int_constant_value(&self, expr: &ast::Expr) -> Option<i64> {
        self.int_constant_value_at(expr, 0, None)
    }

    /// `scope` 是正在展开的字段初始化式所属的类：那棵语法树不在当前体里，不能用当前体的
    /// 名字解析结果（范围是相对当前体的，会互相混淆），简单名只在这个类的成员里找。
    fn int_constant_value_at(
        &self,
        expr: &ast::Expr,
        depth: u32,
        scope: Option<ClassId>,
    ) -> Option<i64> {
        // 引用 final 变量 / 常量字段时会展开它的初始化式，深度限制防止循环
        if depth > 16 {
            return None;
        }
        match expr {
            ast::Expr::ParenExpr(it) => self.int_constant_value_at(&it.expr()?, depth, scope),
            ast::Expr::Literal(_) => int_literal_value(expr),
            ast::Expr::UnaryExpr(it) => {
                let value = self.int_constant_value_at(&it.operand()?, depth, scope)? as i32;
                let value = match it.op_token()?.kind() {
                    SyntaxKind::PLUS => value,
                    SyntaxKind::MINUS => value.wrapping_neg(),
                    SyntaxKind::TILDE => !value,
                    _ => return None,
                };
                Some(i64::from(value))
            }
            ast::Expr::BinaryExpr(it) => {
                let lhs = self.int_constant_value_at(&it.lhs()?, depth, scope)? as i32;
                let rhs = self.int_constant_value_at(&it.rhs()?, depth, scope)? as i32;
                // Java 的 int 运算按 32 位补码回绕，移位距离只取低 5 位
                let value = match it.op_kind()? {
                    SyntaxKind::PLUS => lhs.wrapping_add(rhs),
                    SyntaxKind::MINUS => lhs.wrapping_sub(rhs),
                    SyntaxKind::STAR => lhs.wrapping_mul(rhs),
                    SyntaxKind::SLASH => lhs.checked_div(rhs)?,
                    SyntaxKind::PERCENT => lhs.checked_rem(rhs)?,
                    SyntaxKind::AMP => lhs & rhs,
                    SyntaxKind::PIPE => lhs | rhs,
                    SyntaxKind::CARET => lhs ^ rhs,
                    SyntaxKind::SHL => lhs.wrapping_shl(rhs as u32),
                    SyntaxKind::SHR => lhs.wrapping_shr(rhs as u32),
                    SyntaxKind::USHR => (lhs as u32).wrapping_shr(rhs as u32) as i32,
                    _ => return None,
                };
                Some(i64::from(value))
            }
            ast::Expr::CastExpr(it) => {
                let target = cast_primitive(&it.ty()?)?;
                let value = self.int_constant_value_at(&it.expr()?, depth, scope)? as i32;
                let value = match target {
                    hir_def::PrimitiveType::Byte => i32::from(value as i8),
                    hir_def::PrimitiveType::Short => i32::from(value as i16),
                    hir_def::PrimitiveType::Char => i32::from(value as u16),
                    hir_def::PrimitiveType::Int => value,
                    _ => return None,
                };
                Some(i64::from(value))
            }
            ast::Expr::NameExpr(it) => {
                let name = it.name_ref()?;
                match scope {
                    Some(class) => {
                        let field = crate::members::lookup_field(
                            self.db,
                            self.platform,
                            &Ty::class(class),
                            name.text().as_str(),
                        )?;
                        self.field_constant_value(field.id, depth)
                    }
                    None => match self.result.resolution(name.syntax().text_range())? {
                        Resolution::Local(local) => self.local_constant_value(*local, expr, depth),
                        Resolution::Field(field) => self.field_constant_value(*field, depth),
                        _ => None,
                    },
                }
            }
            ast::Expr::FieldAccess(it) => {
                let name = it.name_ref()?;
                // 字段初始化式里的 `Other.FIELD` 要推断接收者的类型，不做
                if scope.is_some() {
                    return None;
                }
                match self.result.resolution(name.syntax().text_range())? {
                    Resolution::Field(field) => self.field_constant_value(*field, depth),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// final 局部变量的值：展开它的初始化式。
    fn local_constant_value(&self, local: LocalId, expr: &ast::Expr, depth: u32) -> Option<i64> {
        let data = &self.result.locals[local as usize];
        if data.kind != LocalKind::Local {
            return None;
        }
        // long / float / double 的常量不是 int 常量表达式；包装类不是常量变量
        if !matches!(
            data.ty.as_primitive(),
            Some(
                hir_def::PrimitiveType::Byte
                    | hir_def::PrimitiveType::Short
                    | hir_def::PrimitiveType::Char
                    | hir_def::PrimitiveType::Int
            )
        ) {
            return None;
        }
        let root = expr.syntax().ancestors().last()?;
        let decl = root
            .covering_element(data.decl_range)
            .ancestors()
            .find_map(ast::LocalVarDecl::cast)?;
        if !decl
            .modifier_list()
            .is_some_and(|list| list.has(SyntaxKind::FINAL_KW))
        {
            return None;
        }
        let init = decl
            .declarators()
            .find(|d| {
                d.name()
                    .is_some_and(|n| n.syntax().text_range() == data.decl_range)
            })?
            .initializer()?;
        self.int_constant_value_at(&init, depth + 1, None)
    }

    /// `static final` 常量字段的值：class 文件里的 `ConstantValue`，或者源码里能求值的
    /// 初始化式。
    fn field_constant_value(&self, field: FieldId, depth: u32) -> Option<i64> {
        let data = crate::lower::field_data(self.db, field)?;
        if !data.flags.is_static() || !data.flags.is_final() {
            return None;
        }
        // 只有 int 及更窄的整型字段才是 int 常量表达式（long 会改变表达式的类型，
        // 包装类不是常量变量）
        if !matches!(
            crate::lower::field_ty(self.db, field).as_primitive(),
            Some(
                hir_def::PrimitiveType::Byte
                    | hir_def::PrimitiveType::Short
                    | hir_def::PrimitiveType::Char
                    | hir_def::PrimitiveType::Int
            )
        ) {
            return None;
        }
        if let Some(hir_def::FieldConstant::Int(value)) = data.constant {
            return Some(i64::from(value));
        }
        let file = class_decl_file(self.db, field.class)?;
        let root = base_db::parse(self.db, file).syntax_node();
        let node = source_map(self.db, file).to_node(data.decl?, &root)?;
        let declarator = ast::VariableDeclarator::cast(node)?;
        let init = declarator.initializer()?;
        self.int_constant_value_at(&init, depth + 1, Some(field.class))
    }

    /// 表达式确定不是编译期常量（JLS §15.29）：含方法调用、数组访问、自增自减、赋值，或者
    /// 引用了形参、没有 `final` 的局部变量、非 final 字段。
    fn certainly_not_constant(&self, expr: &ast::Expr) -> bool {
        let any = |exprs: Vec<ast::Expr>| exprs.iter().any(|e| self.certainly_not_constant(e));
        match expr {
            ast::Expr::MethodCall(_)
            | ast::Expr::ArrayAccess(_)
            | ast::Expr::AssignExpr(_)
            | ast::Expr::PostfixExpr(_) => true,
            ast::Expr::ParenExpr(it) => any(it.expr().into_iter().collect()),
            ast::Expr::CastExpr(it) => any(it.expr().into_iter().collect()),
            ast::Expr::UnaryExpr(it) => {
                it.op_token().is_some_and(|op| {
                    matches!(
                        op.kind(),
                        syntax::SyntaxKind::PLUS_PLUS | syntax::SyntaxKind::MINUS_MINUS
                    )
                }) || any(it.operand().into_iter().collect())
            }
            ast::Expr::BinaryExpr(it) => any(it.lhs().into_iter().chain(it.rhs()).collect()),
            ast::Expr::ConditionalExpr(it) => any(it
                .condition()
                .into_iter()
                .chain(it.then_expr())
                .chain(it.else_expr())
                .collect()),
            ast::Expr::NameExpr(it) => it
                .name_ref()
                .is_some_and(|name| self.names_non_constant(name.syntax().text_range(), expr)),
            ast::Expr::FieldAccess(it) => it
                .name_ref()
                .is_some_and(|name| self.names_non_constant(name.syntax().text_range(), expr)),
            _ => false,
        }
    }

    /// 名字引用指向的变量确定不是常量变量。
    fn names_non_constant(&self, name_range: TextRange, expr: &ast::Expr) -> bool {
        match self.result.resolution(name_range) {
            Some(Resolution::ArrayLength) => true,
            Some(Resolution::Field(field)) => {
                crate::lower::field_flags(self.db, *field).is_some_and(|flags| !flags.is_final())
            }
            Some(Resolution::Local(local)) => {
                let data = &self.result.locals[*local as usize];
                match data.kind {
                    LocalKind::Local => {
                        // 声明处的修饰符里没有 `final`
                        let root = expr.syntax().ancestors().last();
                        let decl = root.and_then(|root| {
                            root.covering_element(data.decl_range)
                                .ancestors()
                                .find(|n| n.kind() == syntax::SyntaxKind::LOCAL_VAR_DECL)
                        });
                        decl.is_some_and(|decl| {
                            !decl
                                .children()
                                .find_map(ast::ModifierList::cast)
                                .is_some_and(|list| list.has(syntax::SyntaxKind::FINAL_KW))
                        })
                    }
                    LocalKind::Param
                    | LocalKind::LambdaParam
                    | LocalKind::CatchParam
                    | LocalKind::Pattern
                    | LocalKind::Resource
                    | LocalKind::ForeachVar => true,
                    LocalKind::LocalClassField | LocalKind::LocalClassMethod => false,
                }
            }
            _ => false,
        }
    }

    /// 调用的是没有自己类型参数的方法：返回类型只由接收者决定，不依赖目标类型。
    fn is_non_generic_call(&self, expr: &ast::Expr) -> bool {
        let ast::Expr::MethodCall(call) = expr else {
            return false;
        };
        let Some(name) = call.name_ref() else {
            return false;
        };
        match self.result.resolution(name.syntax().text_range()) {
            Some(Resolution::Method(method)) => method_sig(self.db, *method).n_type_params == 0,
            _ => false,
        }
    }

    /// `throw` 的值确定不是 `Throwable`（`throw "x"`、`throw new Object()`）。
    fn check_throwable(&mut self, expr: &ast::Expr, ty: &Ty) {
        if self.suppress_unresolved || !self.has_target_free_type(expr) {
            return;
        }
        if let Some(throwable) = self.not_throwable(ty) {
            self.diagnostic(
                expr.syntax().text_range(),
                InferDiagnosticKind::TypeMismatch {
                    expected: Ty::class(throwable).display(self.db),
                    actual: ty.display(self.db),
                },
            );
        }
    }

    /// 类型确定不是 `Throwable` 的子类型时返回 `java/lang/Throwable` 的类 id（供诊断显示
    /// 期望类型）。基本类型一定不是；类类型只在类型完全已知、不含类型变量、层次结构可靠时
    /// 下结论。未知类型、含类型参数、层次结构不可靠，以及没有 JDK（Lombok 生成的成员等）
    /// 一律放过，避免误报。
    fn not_throwable(&self, ty: &Ty) -> Option<ClassId> {
        if self.suppress_unresolved {
            return None;
        }
        let throwable = hir_def::lookup_class(self.db, self.platform, "java/lang/Throwable")?;
        let wrong = match ty {
            Ty::Primitive(_) => true,
            Ty::Class(..) => self.reliable_class(ty).is_some_and(|class| {
                !is_assignable(
                    self.db,
                    self.platform,
                    &Ty::class(class),
                    &Ty::class(throwable),
                )
            }),
            _ => false,
        };
        wrong.then_some(throwable)
    }

    /// `catch` 形参的类型确定不是 `Throwable` 的子类型时报错（`catch (String s)`）。
    /// javac 把错误定位在类型上，所以按类型的范围上报；范围由调用方给出（单类型，或
    /// 多重 catch 里某一个不兼容的备选）。
    fn check_catch_type(&mut self, range: TextRange, ty: &Ty) {
        // catch 形参必须是类类型（或类类型的交集），不能是类型变量（javac: unexpected type）
        if matches!(ty, Ty::TypeParam(_)) {
            let expected =
                match hir_def::lookup_class(self.db, self.platform, "java/lang/Throwable") {
                    Some(throwable) => Ty::class(throwable).display(self.db),
                    None => "Throwable".to_owned(),
                };
            self.diagnostic(
                range,
                InferDiagnosticKind::TypeMismatch {
                    expected,
                    actual: ty.display(self.db),
                },
            );
            return;
        }
        if let Some(throwable) = self.not_throwable(ty) {
            self.diagnostic(
                range,
                InferDiagnosticKind::TypeMismatch {
                    expected: Ty::class(throwable).display(self.db),
                    actual: ty.display(self.db),
                },
            );
        }
    }

    /// 增强 for 遍历的值确定既不是数组也不是 `Iterable`（`for (String s : "abc")`）。
    fn check_iterable(&mut self, expr: &ast::Expr, ty: &Ty) {
        if self.suppress_unresolved || !self.has_target_free_type(expr) {
            return;
        }
        let Some(iterable) = hir_def::lookup_class(self.db, self.platform, "java/lang/Iterable")
        else {
            return;
        };
        let wrong = match ty {
            // `for (int i : null)`：null 既不是数组也不是 Iterable
            Ty::Null => true,
            Ty::Primitive(_) => true,
            Ty::Class(..) => self.reliable_class(ty).is_some_and(|class| {
                !is_assignable(
                    self.db,
                    self.platform,
                    &Ty::class(class),
                    &Ty::class(iterable),
                )
            }),
            _ => false,
        };
        if wrong {
            self.diagnostic(
                expr.syntax().text_range(),
                InferDiagnosticKind::NotIterable {
                    ty: ty.display(self.db),
                },
            );
        }
    }

    /// `synchronized` 的锁确定是基本类型（`synchronized (1)`）。类型变量、未知类型不报。
    fn check_lock(&mut self, expr: &ast::Expr, ty: &Ty) {
        if self.suppress_unresolved || !self.has_target_free_type(expr) {
            return;
        }
        if ty.is_primitive() {
            self.diagnostic(
                expr.syntax().text_range(),
                InferDiagnosticKind::PrimitiveLock {
                    ty: ty.display(self.db),
                },
            );
        }
    }

    /// `try` 的资源确定不是 `AutoCloseable`（JLS §14.20.3，`try (String s = "x")`）：
    /// 只有类型完全已知、继承链可靠的类才下结论。未知类型、类型变量、数组、基本类型
    /// 以及层次结构没解析全的类一律放过，宁可漏报也不误报。
    fn check_closeable(&mut self, range: TextRange, ty: &Ty) {
        if self.suppress_unresolved {
            return;
        }
        let Some(auto_closeable) =
            hir_def::lookup_class(self.db, self.platform, "java/lang/AutoCloseable")
        else {
            return;
        };
        let Some(class) = self.reliable_class(ty) else {
            return;
        };
        if !is_assignable(
            self.db,
            self.platform,
            &Ty::class(class),
            &Ty::class(auto_closeable),
        ) {
            self.diagnostic(
                range,
                InferDiagnosticKind::TypeMismatch {
                    expected: Ty::class(auto_closeable).display(self.db),
                    actual: ty.display(self.db),
                },
            );
        }
    }

    /// `for (int s : names)`：元素类型确定不能赋给循环变量时报错（被遍历的表达式的类型要是
    /// 声明出来的，判断方式和 `check_assignable` 里一边是非泛型类型的情形一样）。
    fn check_element_type(&mut self, iter_expr: &ast::Expr, iterable: &Ty, declared: &Ty) {
        let element = self.iterable_element(iterable);
        let known = |ty: &Ty| {
            matches!(ty, Ty::Class(..))
                && !ty.contains_unknown()
                && !crate::method_resolution::mentions_type_param(ty)
        };
        let simple = |this: &Self, ty: &Ty| this.is_simple_ty(ty);
        let certain = (expr::has_declared_type(iter_expr)
            || matches!(iter_expr, ast::Expr::ArrayCreationExpr(_)))
            && (simple(self, &element) || known(&element))
            && (simple(self, declared) || known(declared))
            && (simple(self, &element) || simple(self, declared));
        // 元素类型是参数化类型或类型变量（`for (List<Integer> l : listsOfStrings)`）：被遍历的
        // 表达式的类型要完全确定，不是原始类型
        let generic = !self.suppress_unresolved
            && self.type_is_certain(iter_expr)
            && !self.mentions_raw(iterable)
            && self.certainly_incompatible(&element, declared);
        if certain && !is_assignable(self.db, self.platform, &element, declared) || generic {
            self.diagnostic(
                iter_expr.syntax().text_range(),
                InferDiagnosticKind::TypeMismatch {
                    expected: declared.display(self.db),
                    actual: element.display(self.db),
                },
            );
        }
    }

    // ---- 语句 ----

    fn infer_block(&mut self, block: &ast::Block) {
        self.push_scope();
        for stmt in block.statements() {
            self.infer_stmt(&stmt);
        }
        self.pop_scope();
    }

    fn infer_local_var_decl(&mut self, decl: &ast::LocalVarDecl, kind: LocalKind) {
        let ty_node = decl.ty();
        let is_var = ty_node
            .as_ref()
            .is_some_and(|t| self.is_inferred_local_type(t));
        let base = match &ty_node {
            Some(t) if !is_var => self.lower_ty(t),
            _ => Ty::Unknown,
        };
        // 真正的 `var`（不是 Lombok 的 `val` / `var`）
        let java_var = ty_node.as_ref().is_some_and(|t| lower_type(t).is_var());
        let n_declarators = decl.declarators().count();
        for declarator in decl.declarators() {
            if java_var {
                self.check_var_declarator(&declarator, n_declarators);
            }
            let mut declared = base.clone();
            for _ in 0..declarator.extra_dims() {
                declared = Ty::array(declared);
            }
            let mut ty = declared.clone();
            let mut init_certain = false;
            if let Some(init) = declarator.initializer() {
                let expected = if is_var { None } else { Some(&declared) };
                self.declared_target = !is_var;
                if is_var {
                    self.no_target_expr = Some(init.syntax().text_range());
                }
                let actual = self.infer_expr(&init, expected);
                if is_var {
                    init_certain = self.type_is_certain(&init);
                    // `var x = new T() { ... }`：变量的类型是匿名类本身；没有登记成类的匿名类
                    // 表示不出来，按未知处理，避免把 `x.ownMember` 报成找不到。类体为空时不会有
                    // 自己的成员，用推断出的父类型（菱形匿名类也能查到父类型的成员）。
                    let anonymous = match &init {
                        ast::Expr::NewExpr(new) => new.body().map(|body| {
                            (self.class_of_body(&body), body.members().next().is_none())
                        }),
                        _ => None,
                    };
                    if java_var
                        && actual == Ty::Void
                        && matches!(init, ast::Expr::MethodCall(_))
                        && n_declarators == 1
                    {
                        if let Some(name) = declarator.name() {
                            self.diagnostic(
                                name.syntax().text_range(),
                                InferDiagnosticKind::CannotInferVar {
                                    name: name.text(),
                                    reason: base_db::tr!(
                                        "初始值是 void",
                                        "variable initializer is 'void'"
                                    ),
                                },
                            );
                        }
                    }
                    ty = match (actual, anonymous) {
                        (Ty::Null | Ty::Void, _) => Ty::Unknown,
                        (_, Some((Some(class), _))) => this_ty(self.db, class),
                        (actual, Some((None, true))) => actual,
                        (_, Some((None, false))) => Ty::Unknown,
                        (other, None) => other,
                    };
                } else {
                    self.check_assignable(init.syntax().text_range(), &actual, &declared, &init);
                }
            }
            if let Some(name) = declarator.name() {
                let id = self.declare(&name, ty, kind);
                if is_var && !init_certain {
                    self.uncertain_locals.insert(id);
                }
            }
        }
    }

    /// `var` 声明的局部变量推不出类型的写法（JLS §14.4.1）。
    fn check_var_declarator(&mut self, declarator: &ast::VariableDeclarator, n_declarators: usize) {
        let Some(name) = declarator.name() else {
            return;
        };
        let init = declarator.initializer();
        let reason = if n_declarators > 1 {
            base_db::tr!(
                "`var` 不能用在声明多个变量的语句里",
                "'var' is not allowed in a compound declaration"
            )
        } else if declarator.extra_dims() > 0 {
            base_db::tr!(
                "`var` 声明的变量不能带数组维度",
                "'var' is not allowed as an element type of an array"
            )
        } else {
            match &init {
                None => base_db::tr!("没有初始值", "variable has no initializer"),
                Some(ast::Expr::Literal(lit))
                    if lit.kind() == Some(syntax::SyntaxKind::NULL_KW) =>
                {
                    base_db::tr!("初始值是 null", "variable initializer is 'null'")
                }
                Some(ast::Expr::ArrayInitializer(_)) => base_db::tr!(
                    "数组初始化器需要明确的目标类型",
                    "array initializer needs an explicit target type"
                ),
                Some(ast::Expr::LambdaExpr(_)) => base_db::tr!(
                    "lambda 表达式需要明确的目标类型",
                    "lambda expression needs an explicit target type"
                ),
                Some(ast::Expr::MethodRef(_)) => base_db::tr!(
                    "方法引用需要明确的目标类型",
                    "method reference needs an explicit target type"
                ),
                _ => return,
            }
        };
        self.diagnostic(
            name.syntax().text_range(),
            InferDiagnosticKind::CannotInferVar {
                name: name.text(),
                reason,
            },
        );
    }

    fn infer_stmt(&mut self, stmt: &ast::Stmt) {
        match stmt {
            ast::Stmt::Block(block) => self.infer_block(block),
            ast::Stmt::LocalVarDecl(decl) => self.infer_local_var_decl(decl, LocalKind::Local),
            ast::Stmt::ExprStmt(it) => {
                if let Some(expr) = it.expr() {
                    self.infer_expr(&expr, None);
                }
            }
            ast::Stmt::IfStmt(it) => {
                if let Some(cond) = it.condition() {
                    self.infer_condition(&cond);
                }
                if let Some(then) = it.then_branch() {
                    self.infer_stmt(&then);
                }
                if let Some(otherwise) = it.else_branch() {
                    self.infer_stmt(&otherwise);
                }
            }
            ast::Stmt::WhileStmt(it) => {
                if let Some(cond) = it.condition() {
                    self.infer_condition(&cond);
                }
                if let Some(body) = it.body() {
                    self.infer_stmt(&body);
                }
            }
            ast::Stmt::DoWhileStmt(it) => {
                if let Some(body) = it.body() {
                    self.infer_stmt(&body);
                }
                if let Some(cond) = it.condition() {
                    self.infer_condition(&cond);
                }
            }
            ast::Stmt::ForStmt(it) => {
                self.push_scope();
                if let Some(init) = it.init() {
                    if let Some(decl) = init.local_var_decl() {
                        self.infer_local_var_decl(&decl, LocalKind::Local);
                    } else {
                        for expr in init.exprs() {
                            self.infer_expr(&expr, None);
                        }
                    }
                }
                if let Some(cond) = it.condition() {
                    self.infer_condition(&cond);
                }
                if let Some(update) = it.update() {
                    for expr in update.exprs() {
                        self.infer_expr(&expr, None);
                    }
                }
                if let Some(body) = it.body() {
                    self.infer_stmt(&body);
                }
                self.pop_scope();
            }
            ast::Stmt::ForeachStmt(it) => {
                self.push_scope();
                let iterable = it
                    .iterable()
                    .map_or(Ty::Unknown, |e| self.infer_expr(&e, None));
                if let Some(iter_expr) = it.iterable() {
                    self.check_iterable(&iter_expr, &iterable);
                }
                if let Some(param) = it.param() {
                    // JLS 10.2：名字后的数组括号也算进变量类型
                    let extra_dims = param.extra_dims();
                    let ty = match param.ty() {
                        Some(t) if !self.is_inferred_local_type(&t) => {
                            let mut declared = self.lower_ty(&t);
                            for _ in 0..extra_dims {
                                declared = Ty::array(declared);
                            }
                            if let Some(iter_expr) = it.iterable() {
                                self.check_element_type(&iter_expr, &iterable, &declared);
                            }
                            declared
                        }
                        _ => {
                            // JLS 14.14.2 禁止 `var` 带数组括号：`for (var s[] : a)`
                            if extra_dims > 0
                                && param.ty().is_some_and(|t| self.is_inferred_local_type(&t))
                            {
                                if let Some(name) = param.name() {
                                    self.diagnostic(
                                        name.syntax().text_range(),
                                        InferDiagnosticKind::CannotInferVar {
                                            name: name.text(),
                                            reason: base_db::tr!(
                                                "`var` 声明的变量不能带数组维度",
                                                "'var' is not allowed as an element type of an array"
                                            ),
                                        },
                                    );
                                }
                            }
                            self.iterable_element(&iterable)
                        }
                    };
                    let inferred = param.ty().is_none_or(|t| self.is_inferred_local_type(&t));
                    if let Some(name) = param.name() {
                        let id = self.declare(&name, ty, LocalKind::ForeachVar);
                        if inferred {
                            self.uncertain_locals.insert(id);
                        }
                    }
                }
                if let Some(body) = it.body() {
                    self.infer_stmt(&body);
                }
                self.pop_scope();
            }
            ast::Stmt::ReturnStmt(it) => {
                if let Some(expr) = it.expr() {
                    let expected = self.ret_expected.last().cloned().flatten();
                    // 方法体（不是 lambda）里的 return：期望类型是声明的返回类型
                    self.declared_target = self.return_tys.is_empty();
                    let ty = self.infer_expr(&expr, expected.as_ref());
                    if let Some(returns) = self.return_tys.last_mut() {
                        returns.push(ty);
                    } else if let Some(expected) = &expected {
                        self.check_assignable(expr.syntax().text_range(), &ty, expected, &expr);
                    }
                }
            }
            ast::Stmt::ThrowStmt(it) => {
                if let Some(expr) = it.expr() {
                    let ty = self.infer_expr(&expr, None);
                    self.check_throwable(&expr, &ty);
                }
            }
            ast::Stmt::YieldStmt(it) => {
                if let Some(expr) = it.expr() {
                    let ty = self.infer_expr(&expr, None);
                    if let Some(yields) = self.yield_tys.last_mut() {
                        yields.push(ResultTy {
                            ty,
                            expr: Some(expr),
                        });
                    }
                }
            }
            ast::Stmt::AssertStmt(it) => {
                if let Some(cond) = it.condition() {
                    self.infer_condition(&cond);
                }
                if let Some(message) = it.message() {
                    self.infer_expr(&message, None);
                }
            }
            ast::Stmt::SynchronizedStmt(it) => {
                if let Some(lock) = it.lock() {
                    let ty = self.infer_expr(&lock, None);
                    self.check_lock(&lock, &ty);
                }
                if let Some(body) = it.body() {
                    self.infer_block(&body);
                }
            }
            ast::Stmt::TryStmt(it) => {
                self.push_scope();
                if let Some(resources) = it.resource_list() {
                    for resource in resources.resources() {
                        self.infer_resource(&resource);
                    }
                }
                if let Some(body) = it.body() {
                    self.infer_block(&body);
                }
                self.pop_scope();
                for catch in it.catch_clauses() {
                    self.push_scope();
                    if let Some(param) = catch.param() {
                        let ty = match param.ty() {
                            // 多重 catch 的形参按各备选的最小上界算（成员、可赋值性都由它决定）；
                            // 算不出单个类型（交集）时照旧用第一个备选，它的成员和重载多半也对
                            Some(ast::Type::UnionType(union)) => {
                                let alternatives: Vec<(ast::Type, Ty)> = union
                                    .types()
                                    .map(|t| {
                                        let ty = self.lower_ty(&t);
                                        (t, ty)
                                    })
                                    .collect();
                                // 逐个备选检查是不是 Throwable 的子类型：javac 把不兼容的那个
                                // 备选报出来，其它备选、LUB 的成员查找照旧不受影响
                                for (t, ty) in &alternatives {
                                    self.check_catch_type(t.syntax().text_range(), ty);
                                }
                                let tys: Vec<Ty> =
                                    alternatives.into_iter().map(|(_, ty)| ty).collect();
                                let lub = lub(self.db, self.platform, &tys);
                                if lub.is_unknown() || matches!(lub, Ty::Intersection(_)) {
                                    tys.into_iter().next().unwrap_or(Ty::Unknown)
                                } else {
                                    lub
                                }
                            }
                            Some(t) => {
                                let ty = self.lower_ty(&t);
                                // javac 把错误定位在形参类型上
                                self.check_catch_type(t.syntax().text_range(), &ty);
                                ty
                            }
                            None => Ty::Unknown,
                        };
                        if let Some(name) = param.name() {
                            let id = self.declare(&name, ty, LocalKind::CatchParam);
                            self.uncertain_locals.insert(id);
                        }
                    }
                    if let Some(body) = catch.body() {
                        self.infer_block(&body);
                    }
                    self.pop_scope();
                }
                if let Some(body) = it.finally_clause().and_then(|f| f.body()) {
                    self.infer_block(&body);
                }
            }
            ast::Stmt::SwitchStmt(it) => {
                let scrutinee = it
                    .scrutinee()
                    .map_or(Ty::Unknown, |e| self.infer_expr(&e, None));
                if let Some(block) = it.block() {
                    self.infer_switch_block(&block, &scrutinee, false);
                }
            }
            ast::Stmt::LabeledStmt(it) => {
                if let Some(body) = it.body() {
                    self.infer_stmt(&body);
                }
            }
            ast::Stmt::BreakStmt(_) | ast::Stmt::ContinueStmt(_) | ast::Stmt::EmptyStmt(_) => {}
            // 局部类：它是一个真正的类（有 `ClassId`），成员仍在所属的体里就地推断，
            // 这样能看到外层的局部变量
            ast::Stmt::ClassDecl(_)
            | ast::Stmt::InterfaceDecl(_)
            | ast::Stmt::EnumDecl(_)
            | ast::Stmt::RecordDecl(_) => {
                if let Some(body) =
                    ast::TypeDecl::cast(stmt.syntax().clone()).and_then(|decl| decl.body())
                {
                    self.infer_class_body(&body, Ty::Unknown);
                }
            }
        }
    }

    fn infer_resource(&mut self, resource: &ast::Resource) {
        if let Some(declarator) = resource.declarator() {
            let ty_node = resource.ty();
            let is_var = ty_node
                .as_ref()
                .is_some_and(|t| self.is_inferred_local_type(t));
            let declared = match &ty_node {
                Some(t) if !is_var => self.lower_ty(t),
                _ => Ty::Unknown,
            };
            let mut ty = declared.clone();
            // 写出来的类型是确定的；`var` 的类型来自初值，只有初值的类型不依赖目标类型时才敢下结论
            let mut certain = !is_var;
            if let Some(init) = declarator.initializer() {
                let actual = self.infer_expr(&init, if is_var { None } else { Some(&declared) });
                if is_var {
                    ty = actual;
                    certain = self.has_target_free_type(&init);
                } else {
                    self.check_assignable(init.syntax().text_range(), &actual, &declared, &init);
                }
            }
            let range = ty_node
                .as_ref()
                .map(|t| t.syntax().text_range())
                .unwrap_or_else(|| resource.syntax().text_range());
            if certain {
                self.check_closeable(range, &ty);
            }
            if let Some(name) = declarator.name() {
                let id = self.declare(&name, ty, LocalKind::Resource);
                if is_var {
                    self.uncertain_locals.insert(id);
                }
            }
        } else if let Some(expr) = resource.expr() {
            let ty = self.infer_expr(&expr, None);
            if self.has_target_free_type(&expr) {
                self.check_closeable(expr.syntax().text_range(), &ty);
            }
        }
    }

    /// `is_expr` 为真时收集各分支的结果（压在 `yield_tys` 栈顶）。
    fn infer_switch_block(&mut self, block: &ast::SwitchBlock, scrutinee: &Ty, is_expr: bool) {
        // 旧式 `case X:` 的各组语句同属一个块：前面分支里声明的变量后面还能用
        let shared_scope = block.cases().any(|case| !case.is_arrow());
        if shared_scope {
            self.push_scope();
        }
        for case in block.cases() {
            if !shared_scope {
                self.push_scope();
            }
            if let Some(label) = case.label() {
                for expr in label.exprs() {
                    self.infer_case_constant(&expr, scrutinee);
                }
                for pattern in label.patterns() {
                    self.bind_pattern(&pattern, scrutinee);
                }
                if let Some(guard) = label.guard().and_then(|g| g.expr()) {
                    // guard 必须是 boolean（JLS 14.11.1）；和 if 条件一样检查，未知类型不报
                    self.infer_condition(&guard);
                }
            }
            let is_arrow = case.is_arrow();
            for stmt in case.statements() {
                match &stmt {
                    // `case X -> expr;`：表达式的值就是该分支的结果
                    ast::Stmt::ExprStmt(it) if is_arrow && is_expr => {
                        if let Some(expr) = it.expr() {
                            let ty = self.infer_expr(&expr, None);
                            if let Some(yields) = self.yield_tys.last_mut() {
                                yields.push(ResultTy {
                                    ty,
                                    expr: Some(expr),
                                });
                            }
                        }
                    }
                    _ => self.infer_stmt(&stmt),
                }
            }
            if !shared_scope {
                self.pop_scope();
            }
        }
        if shared_scope {
            self.pop_scope();
        }
    }

    /// `case RED:` 里的枚举常量按被匹配表达式的类型解析，不需要限定。
    fn infer_case_constant(&mut self, expr: &ast::Expr, scrutinee: &Ty) {
        if let (ast::Expr::NameExpr(name_expr), Ty::Class(class, _)) = (expr, scrutinee) {
            let is_enum =
                class_header(self.db, *class).is_some_and(|d| d.kind == hir_def::ClassKind::Enum);
            if let (true, Some(name_ref)) = (is_enum, name_expr.name_ref()) {
                if let Some(field) = crate::members::lookup_field(
                    self.db,
                    self.platform,
                    scrutinee,
                    &name_ref.text(),
                ) {
                    let range = name_ref.syntax().text_range();
                    self.result
                        .resolutions
                        .insert(range, Resolution::Field(field.id));
                    self.result
                        .expr_types
                        .insert(expr.syntax().text_range(), field.ty);
                    return;
                }
            }
        }
        let actual = self.infer_expr(expr, Some(scrutinee));
        // `case "a":` 用在 int 的 switch 上
        let constant_switch = scrutinee
            .unboxed(self.db)
            .is_some_and(|p| p != hir_def::PrimitiveType::Boolean)
            || matches!(scrutinee, Ty::Class(class, _)
                if class.binary_name(self.db) == "java/lang/String");
        if constant_switch {
            self.check_assignable(expr.syntax().text_range(), &actual, scrutinee, expr);
        }
    }

    /// 选择器的类型推不出来时，`case` 里的简单名可能是那个枚举的常量，找不到、有歧义也不报。
    /// lambda 会推断两遍，第二遍可能才知道选择器的类型，所以等整个体推断完再看。
    fn drop_enum_label_diagnostics(&mut self, node: &SyntaxNode) {
        let mut diagnostics = std::mem::take(&mut self.result.diagnostics);
        diagnostics.retain(|diagnostic| {
            !matches!(
                diagnostic.kind,
                InferDiagnosticKind::UnresolvedName { .. }
                    | InferDiagnosticKind::AmbiguousField { .. }
                    | InferDiagnosticKind::AmbiguousImport { .. }
            ) || !self.may_be_enum_label(node, diagnostic.range)
        });
        self.result.diagnostics = diagnostics;
    }

    fn may_be_enum_label(&self, node: &SyntaxNode, name: TextRange) -> bool {
        let selector = node
            .covering_element(name)
            .ancestors()
            .find(|n| n.kind() == SyntaxKind::NAME_EXPR)
            .and_then(|n| n.parent())
            .filter(|n| n.kind() == SyntaxKind::SWITCH_LABEL)
            .and_then(|label| {
                label
                    .ancestors()
                    .find(|n| n.kind() == SyntaxKind::SWITCH_BLOCK)
            })
            .and_then(|block| block.parent()?.children().find_map(ast::Expr::cast));
        selector
            .and_then(|e| self.result.type_of(e.syntax().text_range()))
            .is_some_and(Ty::is_unknown)
    }

    /// 给模式里的绑定变量定型。`matched` 是被匹配值的类型。
    fn bind_pattern(&mut self, pattern: &ast::Pattern, matched: &Ty) {
        match pattern {
            ast::Pattern::TypePattern(it) => {
                let (ty, inferred) = match it.ty() {
                    Some(t) if !lower_type(&t).is_var() => (self.lower_ty(&t), false),
                    _ => (matched.clone(), true),
                };
                if let Some(name) = it.name() {
                    if name.text() != "_" {
                        let id = self.declare(&name, ty, LocalKind::Pattern);
                        if inferred {
                            self.uncertain_locals.insert(id);
                        }
                    }
                }
            }
            ast::Pattern::RecordPattern(it) => {
                let record_ty = it.ty().map_or(Ty::Unknown, |t| self.lower_ty(&t));
                // 记录组件 = 该类按声明顺序的实例字段。模式写成原始类型（没写类型实参）时，
                // 组件类型按选择器到该记录类的父类型的类型实参算：
                // `Box<String> b instanceof Box(var v)` 里的 `v` 是 String。
                let mut components: Vec<Ty> = Vec::new();
                let mut is_record = false;
                let mut not_record = false;
                if let Ty::Class(class, args) = &record_ty {
                    if let Some(data) = class_data(self.db, *class) {
                        if data.kind == ClassKind::Record {
                            is_record = true;
                            let selector_super = if args.is_empty() {
                                find_super(self.db, self.platform, matched, *class)
                            } else {
                                None
                            };
                            let effective: &[Ty] = if args.is_empty() {
                                selector_super.as_ref().map_or(&[], |ty| ty.type_args())
                            } else {
                                args
                            };
                            let subst = crate::ty::Subst::for_class(
                                self.db,
                                self.platform,
                                *class,
                                effective,
                            );
                            components = data
                                .fields
                                .iter()
                                .enumerate()
                                .filter(|(_, f)| !f.flags.is_static())
                                .map(|(idx, _)| {
                                    field_ty(
                                        self.db,
                                        FieldId {
                                            class: *class,
                                            idx: idx as u32,
                                        },
                                    )
                                    .subst(&subst)
                                })
                                .collect();
                        } else {
                            not_record = true;
                        }
                    }
                }
                let nested: Vec<ast::Pattern> = it.patterns().collect();
                let type_range = it
                    .ty()
                    .map(|t| t.syntax().text_range())
                    .unwrap_or_else(|| it.syntax().text_range());
                if is_record {
                    // 模式类型和选择器（或外层组件）的类型必须能相互转换（JLS 14.30.3）：
                    // 类型实参对不上（`Box<String> b instanceof Box<Integer>(...)`）也在这里报
                    if !self.suppress_unresolved
                        && !matched.contains_unknown()
                        && self.cast_is_impossible(matched, &record_ty)
                    {
                        self.diagnostic(
                            type_range,
                            InferDiagnosticKind::TypeMismatch {
                                expected: record_ty.display(self.db),
                                actual: matched.display(self.db),
                            },
                        );
                    }
                    // 参数化的记录模式同样不允许未经检查的转换（JLS 14.30.3、5.5）
                    self.check_record_pattern_castable(type_range, matched, &record_ty);
                    if nested.len() != components.len() {
                        let required = components
                            .iter()
                            .map(|ty| ty.display(self.db))
                            .collect::<Vec<_>>()
                            .join(",");
                        let found = nested
                            .iter()
                            .map(pattern_written_type)
                            .collect::<Vec<_>>()
                            .join(",");
                        self.diagnostic(
                            type_range,
                            InferDiagnosticKind::RecordPatternArity { required, found },
                        );
                    }
                } else if not_record
                    && !self.suppress_unresolved
                    // 局部类的解析可能把已经离开作用域的同名类当成候选（`{ class Point {} }`
                    // 之后的 `Point` 应解析到外层的记录），这种地方不下结论
                    && !matches!(
                        &record_ty,
                        Ty::Class(class, _) if local_class_owner(self.db, *class).is_some()
                    )
                {
                    self.diagnostic(
                        type_range,
                        InferDiagnosticKind::RecordPatternNotRecord {
                            ty: record_ty.display(self.db),
                        },
                    );
                }
                for (i, sub) in nested.into_iter().enumerate() {
                    let component = components.get(i).cloned().unwrap_or(Ty::Unknown);
                    if is_record {
                        self.check_component_pattern(&sub, &component);
                    }
                    self.bind_pattern(&sub, &component);
                }
            }
            ast::Pattern::UnnamedPattern(_) => {}
        }
    }

    /// 记录模式的分量模式写了明确的类型时，它必须和组件类型能相互转换：
    /// `Point(String x, int y)` 里 int 组件配 String 模式。
    fn check_component_pattern(&mut self, pattern: &ast::Pattern, component: &Ty) {
        let ast::Pattern::TypePattern(it) = pattern else {
            return;
        };
        let Some(t) = it.ty() else {
            return;
        };
        if lower_type(&t).is_var() {
            return;
        }
        let pattern_ty = self.lower_ty(&t);
        if self.suppress_unresolved
            || component.contains_unknown()
            || pattern_ty.contains_unknown()
            || !self.cast_is_impossible(component, &pattern_ty)
        {
            return;
        }
        self.diagnostic(
            t.syntax().text_range(),
            InferDiagnosticKind::TypeMismatch {
                expected: pattern_ty.display(self.db),
                actual: component.display(self.db),
            },
        );
    }

    /// 体里的类（局部类、它的成员类和匿名类）的声明节点对应的类。
    fn declared_class(&self, decl: &SyntaxNode) -> Option<ClassId> {
        let file = self.scope.file?;
        let idx = self.source.decl_idx(decl)?;
        let binary_name = hir_def::class_at_decl(self.db, self.source.file, idx)?;
        Some(hir_def::class_in_file(self.db, file, &binary_name))
    }

    /// 类体所属的类：类型声明的类体，或者登记成类的匿名类的类体。
    pub(crate) fn class_of_body(&self, body: &ast::ClassBody) -> Option<ClassId> {
        let parent = body.syntax().parent()?;
        if ast::TypeDecl::can_cast(parent.kind()) {
            self.declared_class(&parent)
        } else {
            self.declared_class(body.syntax())
        }
    }

    /// 局部类 / 匿名类里声明的方法或构造器。
    fn declared_method(&self, class: ClassId, decl: &SyntaxNode) -> Option<MethodId> {
        let idx = self.source.decl_idx(decl)?;
        let data = class_data(self.db, class)?;
        let pos = data.methods.iter().position(|m| m.decl == Some(idx))?;
        Some(MethodId {
            class,
            idx: pos as u32,
        })
    }

    /// 匿名类 / 局部类的类体，成员在这里就地推断（能看到外层的局部变量）。
    ///
    /// 有 `ClassId` 的类：`this` 是它自己，成员按类查找，类型名按它的作用域解析。
    /// 没有登记成类的匿名类：`this` 记成父类型 `fallback_ty`，它自己声明的字段和方法登记为
    /// 局部符号，这样类体内部对它们的引用可以解析和跳转。
    fn infer_class_body(&mut self, body: &ast::ClassBody, fallback_ty: Ty) {
        let class = self.class_of_body(body);
        let (this, anonymous) = match class {
            Some(class) => (this_ty(self.db, class), false),
            None => (fallback_ty, true),
        };
        let saved_scope = self.scope;
        if let Some(class) = class {
            self.scope = TypeScope {
                file: self.scope.file,
                class: Some(class),
                method: None,
                in_class_header: false,
                decl_limit: Some(self.source.decl_limit(body.syntax().text_range().start())),
                annotation_name: false,
            };
        }
        self.frames.push(Frame {
            this_ty: this,
            anonymous,
            saved_scope,
        });
        self.frame_scope_base.push(self.scopes.len());
        self.push_scope();

        if anonymous {
            for member in body.members() {
                match &member {
                    ast::Member::FieldDecl(field) => {
                        let base = field.ty().map_or(Ty::Unknown, |t| self.lower_ty(&t));
                        for declarator in field.declarators() {
                            let mut ty = base.clone();
                            for _ in 0..declarator.extra_dims() {
                                ty = Ty::array(ty);
                            }
                            if let Some(name) = declarator.name() {
                                self.declare(&name, ty, LocalKind::LocalClassField);
                            }
                        }
                    }
                    ast::Member::MethodDecl(method) => {
                        let ret = method
                            .return_type()
                            .map_or(Ty::Unknown, |t| self.lower_ty(&t));
                        if let Some(name) = method.name() {
                            self.declare(&name, ret, LocalKind::LocalClassMethod);
                        }
                    }
                    _ => {}
                }
            }
        }

        for constant in body.enum_constants() {
            if let Some(args) = constant.arg_list() {
                for arg in args.args() {
                    self.infer_expr(&arg, None);
                }
            }
            if let Some(constant_body) = constant.body() {
                let enum_ty = class.map_or(Ty::Unknown, Ty::class);
                self.infer_class_body(&constant_body, enum_ty);
            }
        }

        for member in body.members() {
            match &member {
                ast::Member::FieldDecl(field) => {
                    // 和顶层类的字段一样（见 `BodyId::Field`）：按声明的类型推断并检查初始值
                    let base = field.ty().map_or(Ty::Unknown, |t| self.lower_ty(&t));
                    for declarator in field.declarators() {
                        if let Some(init) = declarator.initializer() {
                            let mut ty = base.clone();
                            for _ in 0..declarator.extra_dims() {
                                ty = Ty::array(ty);
                            }
                            self.declared_target = true;
                            let actual = self.infer_expr(&init, Some(&ty));
                            self.check_assignable(init.syntax().text_range(), &actual, &ty, &init);
                        }
                    }
                }
                ast::Member::MethodDecl(method) => {
                    let id = class.and_then(|class| self.declared_method(class, method.syntax()));
                    let ret = match id {
                        Some(id) => method_sig(self.db, id).ret.clone(),
                        None => method
                            .return_type()
                            .map_or(Ty::Unknown, |t| self.lower_ty(&t)),
                    };
                    self.infer_local_function(method.param_list(), method.body(), Some(ret), id);
                }
                ast::Member::ConstructorDecl(ctor) => {
                    let id = class.and_then(|class| self.declared_method(class, ctor.syntax()));
                    self.infer_local_function(ctor.param_list(), ctor.body(), Some(Ty::Void), id);
                }
                ast::Member::InitializerBlock(init) => {
                    if let Some(block) = init.body() {
                        self.infer_block(&block);
                    }
                }
                ast::Member::ClassDecl(_)
                | ast::Member::InterfaceDecl(_)
                | ast::Member::EnumDecl(_)
                | ast::Member::RecordDecl(_)
                | ast::Member::AnnotationTypeDecl(_) => {
                    if let Some(nested) =
                        ast::TypeDecl::cast(member.syntax().clone()).and_then(|d| d.body())
                    {
                        self.infer_class_body(&nested, Ty::Unknown);
                    }
                }
            }
        }

        self.pop_scope();
        self.frame_scope_base.pop();
        if let Some(frame) = self.frames.pop() {
            self.scope = frame.saved_scope;
        }
    }

    /// 匿名类 / 局部类里的方法或构造器。`method` 是它登记在类里的方法：找得到时形参类型
    /// 取自签名，体里的类型名按这个方法的作用域解析。
    fn infer_local_function(
        &mut self,
        params: Option<ast::ParamList>,
        body: Option<ast::Block>,
        ret: Option<Ty>,
        method: Option<MethodId>,
    ) {
        let saved_scope = self.scope;
        let sig = method.map(|method| {
            self.scope.method = Some(method);
            method_sig(self.db, method)
        });
        self.push_scope();
        if let Some(params) = params {
            for (i, param) in params.params().enumerate() {
                let ty = match sig.as_ref().and_then(|sig| sig.params.get(i)) {
                    Some(ty) => ty.clone(),
                    None => self.lower_ref(&hir_def::lower_param_type(&param)),
                };
                if let Some(name) = param.name() {
                    self.declare(&name, ty, LocalKind::Param);
                }
            }
        }
        // 嵌套函数体里的 return 不属于外层 lambda
        let outer_returns = std::mem::take(&mut self.return_tys);
        self.ret_expected.push(ret);
        if let Some(body) = body {
            self.infer_block(&body);
        }
        self.ret_expected.pop();
        self.return_tys = outer_returns;
        self.pop_scope();
        self.scope = saved_scope;
    }
}
