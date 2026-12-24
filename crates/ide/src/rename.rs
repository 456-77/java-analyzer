//! 重命名。
//!
//! 收集定义本身、它的全部引用，以及必须跟着一起改名的关联声明：
//! - 方法：整条覆写链上的所有声明；
//! - 类：它的构造器声明，以及与类同名的源文件；
//! - 记录组件：同名的访问器调用，以及规范构造器（含紧凑构造器）里同名的形参；
//! - 字段：Lombok 生成的 getter / setter / wither / 构建器方法的调用，换成按新字段名生成的名字。
//!   反过来，在这些生成的访问器上重命名等于重命名字段（`getName` → `getTitle` 把字段改成 `title`）。
//!
//! 改名后简单名会被局部变量、内层类的字段捕获的引用，加上 `this.`、`Outer.this.` 或类名限定
//! （[`capture`]）。
//!
//! 冲突检查是保守的：只拦截确定会出错的情况（名字不合法、同一作用域里已有同名符号、
//! 同一个类里已有参数类型擦除后相同的同名方法、目标在依赖库里）。

mod capture;

use base_db::Db;
use hir::{
    class_data, method_sig, AccessorKind, BodyId, ClassId, ClassKind, Definition, FieldData,
    FieldId, LocalDef, MethodId, Modifiers, Name, Semantics, Ty,
};
use ide_db::{
    overrides::{overridden_methods, same_ty, OverriddenMethod},
    search::{find_references_with_docs, refers_to},
    TextEdit,
};
use rustc_hash::FxHashSet;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, TextRange,
};

use crate::{
    navigation::{all_subclasses, definition_at, position_file, super_methods},
    FileId, FilePosition, RangeInfo,
};

/// 跨文件的一组修改。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceChange {
    /// 每个文件里的文本替换，按起始位置排序、互不重叠
    pub edits: Vec<(FileId, Vec<TextEdit>)>,
    /// 需要改名的文件：`(文件, 新路径)`。新路径相对旧文件所在目录，可以带 `..`
    /// （移动文件），也可以只是一个新文件名（原地改名）
    pub file_renames: Vec<(FileId, String)>,
    /// 需要新建的文件：`(旁边的文件, 新文件名, 内容)`，新文件和"旁边的文件"在同一个目录
    pub file_creates: Vec<(FileId, String, String)>,
}

impl SourceChange {
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty() && self.file_renames.is_empty() && self.file_creates.is_empty()
    }

    pub fn single_file(file_id: FileId, mut edits: Vec<TextEdit>) -> SourceChange {
        edits.sort_by_key(|edit| (edit.range.start(), edit.range.end()));
        SourceChange {
            edits: vec![(file_id, edits)],
            file_renames: Vec::new(),
            file_creates: Vec::new(),
        }
    }

    /// 每一处替换可以有各自的新文本（字段改名时，Lombok 访问器的调用点要换成相应的访问器名）。
    fn from_replacements(mut items: Vec<(FileId, TextRange, String)>) -> SourceChange {
        items.sort_by(|(f1, r1, t1), (f2, r2, t2)| {
            (f1, r1.start(), r1.end(), t1).cmp(&(f2, r2.start(), r2.end(), t2))
        });
        items.dedup();
        let mut edits: Vec<(FileId, Vec<TextEdit>)> = Vec::new();
        for (file_id, range, new_text) in items {
            let edit = TextEdit::replace(range, new_text);
            match edits.last_mut() {
                Some((last, list)) if *last == file_id => list.push(edit),
                _ => edits.push((file_id, vec![edit])),
            }
        }
        SourceChange {
            edits,
            file_renames: Vec::new(),
            file_creates: Vec::new(),
        }
    }
}

/// 是否是合法的、非关键字的 Java 标识符。
pub(crate) fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    if !chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$') {
        return false;
    }
    // 借解析器排除关键字：`class <name> {}` 必须能无错误地解析
    ast::CompilationUnit::parse(&format!("class {name} {{}}"))
        .errors()
        .is_empty()
        && !matches!(
            name,
            "var" | "yield" | "record" | "sealed" | "permits" | "_"
        )
}

fn is_constructor(db: &dyn Db, method: MethodId) -> bool {
    class_data(db, method.class)
        .and_then(|d| d.methods.get(method.idx as usize).map(|m| m.is_constructor))
        .unwrap_or(false)
}

/// 构造器上的重命名实际是重命名它的类。
fn rename_target(db: &dyn Db, def: Definition) -> Definition {
    match def {
        Definition::Method(method) if is_constructor(db, method) => Definition::Class(method.class),
        // 规范构造器的形参与记录组件同名，在它上面改名等于改组件
        Definition::Local(local) => canonical_ctor_params(db, local.body.class())
            .into_iter()
            .find(|(_, param)| *param == local)
            .map_or(Definition::Local(local), |(field, _)| {
                Definition::Field(field)
            }),
        other => other,
    }
}

/// 记录的规范构造器的形参，与它们对应的组件。规范构造器的形参名必须与组件名相同
/// （JLS 8.10.4），所以它们跟着组件一起改名：紧凑构造器 `Point { … }` 的隐式形参
/// （声明位置就是组件的名字），以及显式写出的 `Point(int x, int y) { … }` 的形参。
fn canonical_ctor_params(db: &dyn Db, record: ClassId) -> Vec<(FieldId, LocalDef)> {
    let Some(data) = class_data(db, record).filter(|d| d.kind == ClassKind::Record) else {
        return Vec::new();
    };
    // 记录不能声明实例字段，实例字段就是组件，按声明顺序
    let components: Vec<FieldId> = (0..data.fields.len() as u32)
        .filter(|&idx| !data.fields[idx as usize].flags.is_static())
        .map(|idx| FieldId { class: record, idx })
        .collect();
    let mut res = Vec::new();
    for (idx, _) in data.constructors() {
        let method = MethodId { class: record, idx };
        let body = BodyId::Method(method);
        let Some(ctor) =
            hir::body_syntax(db, body).and_then(|(_, node)| ast::ConstructorDecl::cast(node))
        else {
            continue;
        };
        let name_ranges: Vec<TextRange> = match ctor.param_list() {
            None => components
                .iter()
                .filter_map(|&field| Some(Definition::Field(field).source(db)?.focus_range))
                .collect(),
            Some(list) => {
                let sig = method_sig(db, method);
                let canonical = sig.params.len() == components.len()
                    && sig
                        .params
                        .iter()
                        .zip(&components)
                        .all(|(param, &field)| *param == hir::field_ty(db, field));
                if !canonical {
                    continue;
                }
                list.params()
                    .filter_map(|param| Some(param.name()?.syntax().text_range()))
                    .collect()
            }
        };
        if name_ranges.len() != components.len() {
            continue;
        }
        let result = hir::infer(db, body);
        for (&field, range) in components.iter().zip(name_ranges) {
            if let Some(id) = result.local_at_decl(range) {
                res.push((field, LocalDef { body, id }));
            }
        }
    }
    res
}

pub(crate) fn prepare_rename(
    db: &dyn Db,
    position: FilePosition,
) -> Result<RangeInfo<String>, String> {
    let file = position_file(db, position).ok_or(base_db::trs!("未知的文件", "Unknown file"))?;
    let (range, def) = definition_at(db, file, position.offset).ok_or(base_db::trs!(
        "光标处没有可以重命名的符号",
        "No symbol to rename at the cursor"
    ))?;
    let def = rename_target(db, def);
    check_renameable(db, &def)?;
    if let Definition::Method(method) = def {
        check_overridden_renameable(db, method)?;
    }
    let name = def
        .name(db)
        .ok_or(base_db::trs!("这个符号没有名字", "This symbol has no name"))?;
    Ok(RangeInfo {
        range,
        info: name.to_string(),
    })
}

/// 覆写了依赖库里的方法就不能改名。只沿覆写链往上查，比算出整个覆写族（`toString` 这类
/// 方法要扫遍所有子类）便宜得多，`prepareRename` 也能先把它拦下来。
fn check_overridden_renameable(db: &dyn Db, method: MethodId) -> Result<(), String> {
    for sup in super_methods(db, method) {
        check_renameable(db, &Definition::Method(sup)).map_err(|_| {
            base_db::tr!(
                "这个方法覆写了依赖库里的方法，不能重命名",
                "This method overrides a library method and cannot be renamed"
            )
        })?;
    }
    Ok(())
}

fn check_renameable(db: &dyn Db, def: &Definition) -> Result<(), String> {
    match def {
        Definition::Package(_) => Err(base_db::tr!(
            "暂不支持重命名包",
            "Renaming packages is not supported yet"
        )),
        Definition::Local(_) | Definition::TypeParam(_) => Ok(()),
        Definition::Class(_) | Definition::Field(_) | Definition::Method(_) => {
            let class = match def {
                Definition::Class(class) => *class,
                _ => def.container_class().ok_or(base_db::trs!(
                    "找不到所属的类",
                    "Cannot find the enclosing class"
                ))?,
            };
            let is_source = class_data(db, class).is_some_and(|d| d.is_source);
            if !is_source {
                return Err(base_db::tr!(
                    "不能重命名依赖库或 JDK 里的符号",
                    "Cannot rename a symbol from a library or the JDK"
                ));
            }
            let generated = || {
                base_db::tr!(
                    "这个成员是自动生成的，没有可以修改的声明",
                    "This member is generated and has no declaration to edit"
                )
            };
            if def.source(db).is_none() {
                return Err(generated());
            }
            // 合成成员的声明位置指向触发它的字段或类：只有能归到某个字段的访问器
            // 可以重命名（实际改的是字段），其余的（`builder()`、`build()`、日志器字段 …）不行
            match def {
                Definition::Class(class)
                    if class_data(db, *class)
                        .is_some_and(|d| d.flags.contains(Modifiers::SYNTHETIC)) =>
                {
                    return Err(generated());
                }
                Definition::Method(method)
                    if is_synthetic_method(db, *method) && !is_constructor(db, *method) =>
                {
                    if accessor_origin(db, *method).is_none() {
                        return Err(generated());
                    }
                }
                Definition::Field(field) => {
                    let synthetic = class_data(db, field.class)
                        .and_then(|d| d.fields.get(field.idx as usize).map(|f| f.flags))
                        .is_some_and(|flags| flags.contains(Modifiers::SYNTHETIC));
                    if synthetic {
                        return Err(generated());
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }
}

fn is_synthetic_method(db: &dyn Db, method: MethodId) -> bool {
    class_data(db, method.class)
        .and_then(|d| d.methods.get(method.idx as usize).map(|m| m.flags))
        .is_some_and(|flags| flags.contains(Modifiers::SYNTHETIC))
}

/// 合成的访问器（Lombok 的 getter / setter / wither / 构建器方法、记录的访问器）
/// 是从哪个字段生成的、属于哪一种。
pub(crate) fn accessor_origin(db: &dyn Db, method: MethodId) -> Option<(FieldId, AccessorKind)> {
    let data = class_data(db, method.class)?;
    let m = data.methods.get(method.idx as usize)?;
    if m.is_constructor || !m.flags.contains(Modifiers::SYNTHETIC) {
        return None;
    }
    let decl = m.decl?;
    // 字段在本类里；构建器类（合成的嵌套类）的方法对应外层类的字段
    let mut owners = vec![method.class];
    if data.flags.contains(Modifiers::SYNTHETIC) {
        if let Some(outer) = hir::outer_class(db, method.class) {
            owners.push(outer);
        }
    }
    owners.into_iter().find_map(|owner| {
        let owner_data = class_data(db, owner)?;
        owner_data
            .fields
            .iter()
            .enumerate()
            // 构建器里存放设置项的合成字段和设置方法同一个声明位置，不是访问器的来源
            .filter(|(_, f)| f.decl == Some(decl) && !f.flags.contains(Modifiers::SYNTHETIC))
            .find_map(|(idx, f)| {
                AccessorKind::of(f, m).map(|kind| {
                    (
                        FieldId {
                            class: owner,
                            idx: idx as u32,
                        },
                        kind,
                    )
                })
            })
    })
}

/// 字段的全部合成访问器（包括 Lombok 构建器类上的同名方法）。
pub(crate) fn field_accessors(db: &dyn Db, field: FieldId) -> Vec<(MethodId, AccessorKind)> {
    let Some(data) = class_data(db, field.class) else {
        return Vec::new();
    };
    let Some(field_data) = data.fields.get(field.idx as usize) else {
        return Vec::new();
    };
    let mut classes = vec![field.class];
    // 构建器的类名可以由 `lombok.config` 或 `builderClassName` 改掉，不按名字找
    classes.extend(
        data.nested
            .iter()
            .filter_map(|name| hir::nested_class(db, field.class, name)),
    );
    let mut res = Vec::new();
    for class in classes {
        let Some(class_data) = class_data(db, class) else {
            continue;
        };
        for (idx, m) in class_data.methods.iter().enumerate() {
            if m.is_constructor
                || !m.flags.contains(Modifiers::SYNTHETIC)
                || m.decl.is_none()
                || m.decl != field_data.decl
            {
                continue;
            }
            if let Some(kind) = AccessorKind::of(field_data, m) {
                res.push((
                    MethodId {
                        class,
                        idx: idx as u32,
                    },
                    kind,
                ));
            }
        }
    }
    res
}

/// 手写的构建器里 Lombok 为字段 `field` 补的私有字段，以及它的名字比字段名多出的后缀
/// （`@Singular` 映射的 `$key` / `$value`，`@Builder.Default` 的 `$value` / `$set`）。
pub(crate) fn builder_fields(db: &dyn Db, field: FieldId) -> Vec<(FieldId, String)> {
    let Some(data) = class_data(db, field.class) else {
        return Vec::new();
    };
    let Some(field_data) = data.fields.get(field.idx as usize) else {
        return Vec::new();
    };
    let mut res = Vec::new();
    for class in data
        .nested
        .iter()
        .filter_map(|name| hir::nested_class(db, field.class, name))
    {
        let Some(class_data) = class_data(db, class) else {
            continue;
        };
        for (idx, f) in class_data.fields.iter().enumerate() {
            // 静态的是 `@FieldNameConstants` 的常量
            if f.decl.is_none()
                || f.decl != field_data.decl
                || !f.flags.contains(Modifiers::SYNTHETIC)
                || f.flags.is_static()
            {
                continue;
            }
            if let Some(suffix) = f.name.strip_prefix(field_data.name.as_str()) {
                let id = FieldId {
                    class,
                    idx: idx as u32,
                };
                res.push((id, suffix.to_owned()));
            }
        }
    }
    res
}

/// 方法所在的整个覆写族：它覆写的、覆写它的，以及这些方法的其它覆写者（含兄弟实现，
/// 例如同一接口的另一个实现类），一直追到不再有新成员。覆写关系和非法覆写检查用的是同一个
/// 判断（[`overridden_methods`]）。判断不了的方法（形参类型解析不出来、泛型方法的类型参数
/// 上界不完全相同）按粗略的覆写链（[`refers_to`] 的判断，[`loose_method_family`]）决定
/// 要不要算进来。
pub(crate) fn method_family(db: &dyn Db, method: MethodId) -> Vec<MethodId> {
    let is_static = |m: MethodId| hir::method_flags(db, m).is_some_and(|f| f.is_static());
    let Some(name) = Definition::Method(method).name(db) else {
        return vec![method];
    };
    // 静态方法只会隐藏，不参与覆写
    if is_static(method) {
        return vec![method];
    }
    let loose = loose_method_family(db, method);
    // 起点自己就判断不了：完全照粗略的覆写链（[`refers_to`] 的判断）
    if overridden_methods(db, method).undecided {
        return loose;
    }
    let mut family: Vec<MethodId> = vec![method];
    let mut seen: FxHashSet<MethodId> = family.iter().copied().collect();
    let mut next = 0;
    while let Some(&member) = family.get(next) {
        next += 1;
        let overridden = overridden_methods(db, member);
        for o in &overridden.methods {
            let decided = same_type_param_bounds(db, member, o);
            if (decided || loose.contains(&o.method))
                && !is_static(o.method)
                && seen.insert(o.method)
            {
                family.push(o.method);
            }
        }
        for sub in all_subclasses(db, member.class) {
            let Some(data) = class_data(db, sub) else {
                continue;
            };
            for (idx, m) in data.methods_named(&name) {
                let candidate = MethodId { class: sub, idx };
                if seen.contains(&candidate) || m.flags.is_static() {
                    continue;
                }
                let overridden = overridden_methods(db, candidate);
                let decided = match overridden.methods.iter().find(|o| o.method == member) {
                    Some(o) if same_type_param_bounds(db, candidate, o) => true,
                    Some(_) => false,
                    None if overridden.undecided => false,
                    None => continue,
                };
                if decided || loose.contains(&candidate) {
                    seen.insert(candidate);
                    family.push(candidate);
                }
            }
        }
    }
    family
}

/// 粗略的覆写链（[`refers_to`] 的判断）：起点、它的父方法，以及这些类的子类里
/// [`refers_to`] 起点的方法。
fn loose_method_family(db: &dyn Db, method: MethodId) -> Vec<MethodId> {
    let target = Definition::Method(method);
    let Some(name) = target.name(db) else {
        return vec![method];
    };
    let mut family: Vec<MethodId> = vec![method];
    family.extend(super_methods(db, method));

    // 链上每个声明类的全部子类里，同一族的方法
    let roots: Vec<ClassId> = family.iter().map(|m| m.class).collect();
    let mut seen: FxHashSet<MethodId> = family.iter().copied().collect();
    for root in roots {
        for sub in all_subclasses(db, root) {
            let Some(data) = class_data(db, sub) else {
                continue;
            };
            for (idx, _) in data.methods_named(&name) {
                let candidate = MethodId { class: sub, idx };
                if seen.contains(&candidate) {
                    continue;
                }
                if refers_to(db, &Definition::Method(candidate), &target) {
                    seen.insert(candidate);
                    family.push(candidate);
                }
            }
        }
    }
    family
}

/// 覆写关系只按位置对应方法的类型参数，不比较它们的上界（JLS §8.4.4 要求相同）；改名时再
/// 比较一次。`sub` 不是泛型方法时（靠擦除覆写）没有可比的。
fn same_type_param_bounds(db: &dyn Db, sub: MethodId, overridden: &OverriddenMethod) -> bool {
    let platform = hir::Platform::of_class(db, sub.class);
    let n = method_sig(db, sub).n_type_params;
    (0..n).all(|idx| {
        let bounds = |owner| {
            hir::type_param_bounds(db, hir::TypeParamId { owner, idx })
                .iter()
                .map(|b| b.subst(&overridden.subst))
                .collect::<Vec<Ty>>()
        };
        let own = bounds(hir::GenericOwner::Method(sub));
        let sup = bounds(hir::GenericOwner::Method(overridden.method));
        own.len() == sup.len()
            && own
                .iter()
                .zip(&sup)
                .all(|(a, b)| !a.contains_unknown() && same_ty(db, platform, a, b))
    })
}

fn check_conflicts(db: &dyn Db, def: &Definition, new_name: &str) -> Result<(), String> {
    match def {
        Definition::Local(local) => {
            let result = hir::infer(db, local.body);
            // 局部类、匿名类的类体是单独的作用域：里面同名的局部符号只遮蔽它自己的类体，
            // 只有这个类体里用到了被改名的符号（改名后会被它捕获）才冲突
            let body_node = hir::body_syntax(db, local.body).map(|(_, node)| node);
            let class_bodies: Vec<TextRange> = body_node
                .iter()
                .flat_map(|node| node.descendants())
                .filter(|n| n.kind() == SyntaxKind::CLASS_BODY)
                .map(|n| n.text_range())
                .collect();
            let scope_of = |range: TextRange| {
                class_bodies
                    .iter()
                    .filter(|body| body.contains_range(range))
                    .min_by_key(|body| body.len())
                    .copied()
            };
            let own_scope = scope_of(result.local(local.id).decl_range);
            let uses: Vec<TextRange> = result
                .resolutions()
                .filter(|(_, r)| matches!(r, hir::Resolution::Local(id) if *id == local.id))
                .map(|(range, _)| range)
                .collect();
            let used_in = |body: Option<TextRange>| {
                body.is_some_and(|body| uses.iter().any(|u| body.contains_range(*u)))
            };
            let clash = result.locals().iter().enumerate().any(|(id, other)| {
                if id as u32 == local.id || other.name != new_name {
                    return false;
                }
                // 被改名的符号自己在局部类、匿名类里时照旧：方法体里有同名的局部符号就冲突
                // （改名后可能遮蔽外层的同名符号）
                let scope = scope_of(other.decl_range);
                own_scope.is_some() || scope == own_scope || used_in(scope)
            });
            // 局部类、匿名类里同名的字段：类体里用到了被改名的符号时，改名后会被字段捕获；
            // 被改名的符号自己声明在这个类里时只是合法地遮蔽自己类的字段
            let own_decl = result.local(local.id).decl_range;
            let field_capture = body_node
                .iter()
                .flat_map(|node| node.descendants())
                .filter_map(ast::FieldDecl::cast)
                .filter(|field| {
                    field
                        .declarators()
                        .any(|d| d.name().is_some_and(|n| n.text() == new_name))
                })
                .any(|field| {
                    let scope = scope_of(field.syntax().text_range());
                    !scope.is_some_and(|body| body.contains_range(own_decl)) && used_in(scope)
                });
            let clash = clash || field_capture;
            if clash {
                return Err(base_db::tr!(
                    "这个方法体里已经有名为 `{new_name}` 的局部符号",
                    "A local symbol named `{new_name}` already exists in this method body"
                ));
            }
        }
        Definition::Field(field) => {
            if class_data(db, field.class).is_some_and(|d| d.field_named(new_name).is_some()) {
                return Err(base_db::tr!(
                    "类里已经有名为 `{new_name}` 的字段",
                    "The class already has a field named `{new_name}`"
                ));
            }
            // Renaming a record component introduces an implicit accessor `new_name()`:
            // an existing zero-parameter method with the same name and a different return
            // type makes that accessor invalid. An explicit accessor with the component's
            // exact type matches the implicit declaration and stays legal.
            if let Some(data) = class_data(db, field.class) {
                let is_component = data.kind == ClassKind::Record
                    && data
                        .fields
                        .get(field.idx as usize)
                        .is_some_and(|f| !f.flags.is_static());
                if is_component {
                    let component_ty = hir::field_ty(db, *field);
                    let mut clash = false;
                    for (idx, m) in data.methods_named(new_name) {
                        if m.is_constructor || !m.params.is_empty() {
                            continue;
                        }
                        let sig = method_sig(
                            db,
                            MethodId {
                                class: field.class,
                                idx,
                            },
                        );
                        if sig.ret != component_ty {
                            clash = true;
                            break;
                        }
                    }
                    if clash {
                        return Err(base_db::tr!(
                            "记录里已经有返回类型不同的空参方法 `{new_name}`，改名后隐式访问器会变成非法声明",
                            "The record already has a `{new_name}` method with a different return type; the implicit accessor would become invalid"
                        ));
                    }
                }
            }
        }
        Definition::Class(class) => {
            let binary_name = class.binary_name(db);
            let sibling = match binary_name.rfind(['/', '$']) {
                Some(idx) => format!("{}{new_name}", &binary_name[..=idx]),
                None => new_name.to_owned(),
            };
            let from = hir::class_decl_file(db, *class);
            if hir::lookup_class_from(db, from, &sibling).is_some() {
                return Err(base_db::tr!(
                    "已经存在名为 `{new_name}` 的类",
                    "A class named `{new_name}` already exists"
                ));
            }
        }
        Definition::Method(method) => {
            // 同一个类里同名、参数类型擦除后相同的方法会变成重复声明；
            // 参数类型解析不出来时按参数个数保守判断
            if let Some(data) = class_data(db, method.class) {
                // 两组签名都在声明它们的类里擦除
                let platform = hir::Platform::of_class(db, method.class);
                let erased_params = |idx: u32| -> Vec<Ty> {
                    method_sig(
                        db,
                        MethodId {
                            class: method.class,
                            idx,
                        },
                    )
                    .params
                    .iter()
                    .map(|ty| ty.erasure(db, platform))
                    .collect()
                };
                let own = erased_params(method.idx);
                let clash = data.methods_named(new_name).any(|(idx, other)| {
                    if other.is_constructor || other.params.len() != own.len() {
                        return false;
                    }
                    let theirs = erased_params(idx);
                    own.iter()
                        .zip(&theirs)
                        .all(|(a, b)| a == b || a.contains_unknown() || b.contains_unknown())
                });
                if clash {
                    return Err(base_db::tr!(
                        "类里已经有参数类型相同的方法 `{new_name}`",
                        "The class already has a method `{new_name}` with the same parameter types"
                    ));
                }
            }
        }
        Definition::TypeParam(param) => {
            // Names inside one type-parameter list must stay unique
            let duplicated = match param.owner {
                hir::GenericOwner::Class(class) => class_data(db, class).is_some_and(|d| {
                    d.type_params
                        .iter()
                        .enumerate()
                        .any(|(idx, tp)| idx != param.idx as usize && tp.name == new_name)
                }),
                hir::GenericOwner::Method(method) => {
                    class_data(db, method.class).is_some_and(|d| {
                        d.methods.get(method.idx as usize).is_some_and(|m| {
                            m.type_params
                                .iter()
                                .enumerate()
                                .any(|(idx, tp)| idx != param.idx as usize && tp.name == new_name)
                        })
                    })
                }
            };
            if duplicated {
                return Err(base_db::tr!(
                    "同一个泛型参数表里已经有 `{new_name}`",
                    "A type parameter `{new_name}` already exists in the same parameter list"
                ));
            }
        }
        Definition::Package(_) => {}
    }
    Ok(())
}

pub(crate) fn rename(
    db: &dyn Db,
    position: FilePosition,
    new_name: &str,
) -> Result<SourceChange, String> {
    if !is_valid_identifier(new_name) {
        return Err(base_db::tr!(
            "`{new_name}` 不是合法的 Java 标识符",
            "`{new_name}` is not a valid Java identifier"
        ));
    }
    let file = position_file(db, position).ok_or(base_db::trs!("未知的文件", "Unknown file"))?;
    let (_, def) = definition_at(db, file, position.offset).ok_or(base_db::trs!(
        "光标处没有可以重命名的符号",
        "No symbol to rename at the cursor"
    ))?;
    let def = rename_target(db, def);
    check_renameable(db, &def)?;
    if def.name(db).is_some_and(|old| old == new_name) {
        return Ok(SourceChange::default());
    }
    // 重命名合成的访问器等于重命名它的字段：`getName` → `getTitle` 把字段改成 `title`，
    // 其它访问器跟着字段一起改
    let (def, new_name) = match &def {
        Definition::Method(method) => match accessor_origin(db, *method) {
            Some((field, kind)) => {
                let field_data = class_data(db, field.class)
                    .and_then(|d| d.fields.get(field.idx as usize).cloned())
                    .ok_or(base_db::trs!("找不到字段", "Cannot find the field"))?;
                let field_name = kind
                    .field_name_for(&field_data, new_name)
                    .filter(|name| is_valid_identifier(name))
                    .ok_or_else(|| {
                        base_db::tr!(
                            "`{new_name}` 不是字段 `{}` 生成的访问器能用的名字",
                            "`{new_name}` is not a valid accessor name for the field `{}`",
                            field_data.name
                        )
                    })?;
                (Definition::Field(field), field_name.to_string())
            }
            None => (def, new_name.to_owned()),
        },
        _ => (def, new_name.to_owned()),
    };
    let new_name = new_name.as_str();
    let old_name = def
        .name(db)
        .ok_or(base_db::trs!("这个符号没有名字", "This symbol has no name"))?;
    if old_name == new_name {
        return Ok(SourceChange::default());
    }
    check_conflicts(db, &def, new_name)?;

    let mut items: Vec<(FileId, TextRange, String)> = Vec::new();
    let add_declaration = |def: &Definition, items: &mut Vec<(FileId, TextRange, String)>| {
        if let Some(source) = def.source(db) {
            items.push((
                source.file.file_id(db),
                source.focus_range,
                new_name.to_owned(),
            ));
        }
    };
    let add_references_as =
        |def: &Definition, text: &str, items: &mut Vec<(FileId, TextRange, String)>| {
            items.extend(
                find_references_with_docs(db, def)
                    .into_iter()
                    .map(|r| (r.file_id, r.range, text.to_owned())),
            );
        };
    let add_references = |def: &Definition, items: &mut Vec<(FileId, TextRange, String)>| {
        add_references_as(def, new_name, items);
    };

    let mut file_renames = Vec::new();
    // 改名后简单名会指向别的声明的引用，换成带限定的写法
    let mut qualified = Vec::new();
    match &def {
        Definition::Method(method) => {
            check_overridden_renameable(db, *method)?;
            let family = method_family(db, *method);
            for member in &family {
                let member_def = Definition::Method(*member);
                check_renameable(db, &member_def).map_err(|_| {
                    base_db::tr!(
                        "这个方法覆写了依赖库里的方法，不能重命名",
                        "This method overrides a library method and cannot be renamed"
                    )
                })?;
                // 起点之外的成员所在的类里也可能已经有同签名的新名字方法
                if member != method {
                    check_conflicts(db, &member_def, new_name)?;
                }
                add_declaration(&member_def, &mut items);
            }
            // 菱形匿名类里的覆写（没有登记成类，覆写链里没有它们）
            for (file, member) in crate::navigation::diamond_anonymous_overrides(db, &family) {
                items.push((file.file_id(db), member.name_range, new_name.to_owned()));
            }
            // 引用搜索按祖先/子孙关系匹配，兄弟实现之间互不匹配：从族里最上层的方法（族里没有
            // 它覆写的方法）各搜一次，就覆盖了全族的调用点。搜索对重载的区分是粗略的，再按
            // 引用处解析到的方法过滤：解析到族外的方法（同名的另一个重载）不改，解析不出来的
            // （文档注释里的提及）照旧改
            let roots = family.iter().filter(|member| {
                !overridden_methods(db, **member)
                    .methods
                    .iter()
                    .any(|o| family.contains(&o.method))
            });
            for root in roots {
                for r in find_references_with_docs(db, &Definition::Method(*root)) {
                    let found = base_db::source_file(db, r.file_id)
                        .and_then(|file| definition_at(db, file, r.range.start()));
                    let outside = found.is_some_and(
                        |(_, found)| !matches!(found, Definition::Method(m) if family.contains(&m)),
                    );
                    if !outside {
                        items.push((r.file_id, r.range, new_name.to_owned()));
                    }
                }
            }
        }
        Definition::Class(class) => {
            add_declaration(&def, &mut items);
            add_references(&def, &mut items);
            let data = class_data(db, *class).ok_or(base_db::trs!(
                "找不到类的数据",
                "Cannot find the class data"
            ))?;
            for (idx, ctor) in data.constructors() {
                // 隐式构造器的声明位置就是类本身，不重复添加
                if ctor.decl != data.decl {
                    add_declaration(
                        &Definition::Method(MethodId { class: *class, idx }),
                        &mut items,
                    );
                }
            }
            // 顶层类与文件同名时文件也要改名
            if data.outer.is_none() {
                if let Some(source) = def.source(db) {
                    let sema = Semantics::new(db);
                    let cu = sema.parse(source.file);
                    let top_level_count = cu.type_decls().count();
                    let is_public = data.flags.visibility() == hir::Visibility::Public;
                    if is_public || top_level_count == 1 {
                        file_renames.push((source.file.file_id(db), format!("{new_name}.java")));
                    }
                }
            }
        }
        Definition::Field(field) => {
            add_declaration(&def, &mut items);
            add_references(&def, &mut items);
            qualified = capture::field_rename(db, *field, &old_name, new_name)?;
            // Lombok 生成的访问器：调用点换成按新字段名生成的访问器名
            if let Some(field_data) =
                class_data(db, field.class).and_then(|d| d.fields.get(field.idx as usize).cloned())
            {
                let renamed = FieldData {
                    name: Name::new(new_name),
                    ..field_data
                };
                for (accessor, kind) in field_accessors(db, *field) {
                    let accessor_name = kind.name_for(&renamed);
                    add_references_as(&Definition::Method(accessor), &accessor_name, &mut items);
                }
                for (builder_field, suffix) in builder_fields(db, *field) {
                    add_references_as(
                        &Definition::Field(builder_field),
                        &format!("{new_name}{suffix}"),
                        &mut items,
                    );
                }
            }
            // 记录组件的访问器与组件同名
            if let Some(data) = class_data(db, field.class) {
                if data.kind == ClassKind::Record {
                    let accessor = data.methods.iter().position(|m| {
                        !m.is_constructor && m.name == old_name && m.params.is_empty()
                    });
                    if let Some(idx) = accessor {
                        let method = Definition::Method(MethodId {
                            class: field.class,
                            idx: idx as u32,
                        });
                        add_references(&method, &mut items);
                    }
                }
            }
            if let Some((_, param)) = canonical_ctor_params(db, field.class)
                .into_iter()
                .find(|(f, _)| f == field)
            {
                // 构造器体里可能已经有叫新名字的局部变量
                check_conflicts(db, &Definition::Local(param), new_name)?;
                add_declaration(&Definition::Local(param), &mut items);
                add_references(&Definition::Local(param), &mut items);
            }
        }
        Definition::Local(_) | Definition::TypeParam(_) => {
            add_declaration(&def, &mut items);
            add_references(&def, &mut items);
            if let Definition::Local(local) = &def {
                qualified = capture::local_rename(db, *local, new_name)?;
            }
        }
        Definition::Package(_) => {
            return Err(base_db::tr!(
                "暂不支持重命名包",
                "Renaming packages is not supported yet"
            ))
        }
    }

    items.retain(|(file, range, _)| !qualified.iter().any(|(f, r, _)| f == file && r == range));
    items.extend(qualified);
    let mut change = SourceChange::from_replacements(items);
    change.file_renames = file_renames;
    Ok(change)
}
