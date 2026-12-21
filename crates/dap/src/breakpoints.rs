//! 行断点：源文件 → 类 → 方法行号表 → 代码位置。
//!
//! 设置断点时，已经加载的类直接查行号表装上断点；还没加载的类注册 `ClassPrepare` 事件
//! （类名模式 `pkg.Outer` 和 `pkg.Outer$*`，挂起事件线程），类准备好时再装，装好后发 `breakpoint`
//! 事件告诉客户端断点已生效。行上没有代码时挪到同一方法里的下一行代码。

use std::{path::Path, rc::Rc};

use base_db::{tr, trs};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    eval,
    jdwp::{
        event_kind, signature_to_type_name, suspend_policy, type_name_to_signature, LineTable,
        Location, Modifier, Vm, CLASS_STATUS_PREPARED,
    },
    session::Session,
    sources::SourceClasses,
};

#[derive(Debug)]
pub(crate) struct Breakpoint {
    pub id: i64,
    /// 请求的行（从 1 开始）
    pub line: i32,
    pub condition: Option<String>,
    pub hit_condition: Option<String>,
    pub log_message: Option<String>,
    /// 只挂起命中的线程（DAP 扩展 `suspendPolicy: "thread"`），默认挂起全部线程
    pub suspend_thread: bool,
    pub hits: u64,
    /// 已设置的 JDWP 断点请求
    pub requests: Vec<i32>,
    /// 实际生效的行（可能因为请求的行没有代码而往后挪）
    pub actual_line: Option<i32>,
    /// 当前位置是挪过来的；之后加载的类里有这一行的代码时改用那里
    pub moved: bool,
}

impl Breakpoint {
    fn new(line: i32) -> Breakpoint {
        Breakpoint {
            id: 0,
            line,
            condition: None,
            hit_condition: None,
            log_message: None,
            suspend_thread: false,
            hits: 0,
            requests: Vec::new(),
            actual_line: None,
            moved: false,
        }
    }
}

#[derive(Debug)]
pub(crate) struct SourceBreakpoints {
    pub classes: SourceClasses,
    pub prepare_requests: Vec<i32>,
    pub breakpoints: Vec<Breakpoint>,
    /// 已经处理过的类
    pub examined: Vec<u64>,
}

impl SourceBreakpoints {
    /// JVM 断开后清掉所有 JDWP 侧的状态。
    pub fn reset(&mut self) {
        self.prepare_requests.clear();
        self.examined.clear();
        for bp in &mut self.breakpoints {
            bp.requests.clear();
            bp.actual_line = None;
            bp.moved = false;
        }
    }
}

/// DAP `ExceptionBreakMode`：异常抛出时何时停下。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ExceptionBreakMode {
    Never,
    Always,
    Unhandled,
    UserUnhandled,
}

impl ExceptionBreakMode {
    /// 映射到 JDWP `ExceptionOnly` 的 `(caught, uncaught)`。
    pub(crate) fn to_flags(self) -> (bool, bool) {
        match self {
            ExceptionBreakMode::Never => (false, false),
            ExceptionBreakMode::Always => (true, true),
            ExceptionBreakMode::Unhandled => (false, true),
            // JDWP `ExceptionOnly` 不区分 user-unhandled，按 uncaught 处理
            ExceptionBreakMode::UserUnhandled => (false, true),
        }
    }
}

/// DAP `ExceptionPathSegment`。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExceptionPathSegment {
    #[serde(default)]
    negate: bool,
    #[serde(default)]
    names: Vec<String>,
}

/// DAP `ExceptionOptions`。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExceptionOptionArgs {
    #[serde(default)]
    path: Option<Vec<ExceptionPathSegment>>,
    break_mode: ExceptionBreakMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExceptionTarget {
    /// 没给 `path`（或 `path` 为空）：匹配所有异常（JDWP `refTypeID = 0`）
    All,
    /// 指定的全限定类名（子类由 JDWP `ExceptionOnly` 自动覆盖）
    Classes(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExceptionBreakpoint {
    pub id: i64,
    pub target: ExceptionTarget,
    pub caught: bool,
    pub uncaught: bool,
    /// 已注册的 `ClassPrepare` 请求
    pub prepare_requests: Vec<i32>,
    /// 已装上的 JDWP `Exception` 请求
    pub requests: Vec<i32>,
    /// 已经处理过的类
    pub examined: Vec<u64>,
}

impl ExceptionBreakpoint {
    fn is_active(&self) -> bool {
        self.caught || self.uncaught
    }

    fn matches_class(&self, class_name: &str) -> bool {
        match &self.target {
            ExceptionTarget::All => false,
            ExceptionTarget::Classes(names) => names.iter().any(|n| n == class_name),
        }
    }

    /// JVM 断开后清掉所有 JDWP 侧的状态。
    pub fn reset(&mut self) {
        self.prepare_requests.clear();
        self.requests.clear();
        self.examined.clear();
    }
}

/// 解析 `setExceptionBreakpoints` 的 `exceptionOptions` 参数。
pub(crate) fn parse_exception_options(args: &Value) -> anyhow::Result<Vec<ExceptionBreakpoint>> {
    let Some(raw) = args.get("exceptionOptions") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let options: Vec<ExceptionOptionArgs> = serde_json::from_value(raw.clone()).map_err(|err| {
        anyhow::anyhow!(
            "{}: {err}",
            trs!(
                "exceptionOptions 参数格式不对",
                "Malformed exceptionOptions arguments"
            )
        )
    })?;
    let mut out = Vec::with_capacity(options.len());
    for option in options {
        let (caught, uncaught) = option.break_mode.to_flags();
        let target = match option.path {
            None => ExceptionTarget::All,
            Some(segments) if segments.is_empty() => ExceptionTarget::All,
            Some(segments) => {
                // 多段 `path` 展平成全限定类名列表；JDWP `ExceptionOnly` 没有排除形式，`negate: true` 直接报错
                let mut names = Vec::new();
                for segment in segments {
                    anyhow::ensure!(
                        !segment.negate,
                        trs!(
                            "不支持 exceptionOptions.path 里的 negate",
                            "negate in exceptionOptions.path is not supported"
                        )
                    );
                    for name in segment.names {
                        let name = name.trim();
                        if !name.is_empty() && !names.iter().any(|existing| existing == name) {
                            names.push(name.to_owned());
                        }
                    }
                }
                ExceptionTarget::Classes(names)
            }
        };
        out.push(ExceptionBreakpoint {
            id: 0,
            target,
            caught,
            uncaught,
            prepare_requests: Vec::new(),
            requests: Vec::new(),
            examined: Vec::new(),
        });
    }
    Ok(out)
}

/// 每个旧项对应新设置里第一个还没被对应、完全相同（目标、caught、uncaught）的有效项，返回它的 ID。
fn pair_identical_entries(
    old: &[ExceptionBreakpoint],
    new: &[ExceptionBreakpoint],
) -> Vec<Option<i64>> {
    let mut taken = vec![false; new.len()];
    old.iter()
        .map(|bp| {
            let i = (0..new.len()).find(|&i| {
                !taken[i]
                    && new[i].is_active()
                    && (&new[i].target, new[i].caught, new[i].uncaught)
                        == (&bp.target, bp.caught, bp.uncaught)
            })?;
            taken[i] = true;
            Some(new[i].id)
        })
        .collect()
}

/// 给一个已准备好的异常类装上 JDWP `ExceptionOnly` 请求。
fn install_exception_class(vm: &Vm, bp: &mut ExceptionBreakpoint, class: u64) -> bool {
    if !bp.is_active() || bp.examined.contains(&class) {
        return false;
    }
    bp.examined.push(class);
    match vm.set_event(
        event_kind::EXCEPTION,
        suspend_policy::ALL,
        &[Modifier::ExceptionOnly {
            class,
            caught: bp.caught,
            uncaught: bp.uncaught,
        }],
    ) {
        Ok(request) => {
            bp.requests.push(request);
            true
        }
        Err(err) => {
            tracing::warn!("设置异常断点失败: {err:#}");
            false
        }
    }
}

/// 给一条 `ExceptionBreakpoint` 注册 `ClassPrepare`（若按类过滤）并装上已加载类的异常请求。
fn install_exception_breakpoint(vm: &Vm, bp: &mut ExceptionBreakpoint) -> anyhow::Result<()> {
    if !bp.is_active() {
        return Ok(());
    }
    match &bp.target {
        ExceptionTarget::All => {
            if bp.requests.is_empty() {
                let request = vm.set_event(
                    event_kind::EXCEPTION,
                    suspend_policy::ALL,
                    &[Modifier::ExceptionOnly {
                        class: 0,
                        caught: bp.caught,
                        uncaught: bp.uncaught,
                    }],
                )?;
                bp.requests.push(request);
            }
        }
        ExceptionTarget::Classes(names) => {
            let names = names.clone();
            if bp.prepare_requests.is_empty() {
                // 先注册事件再查已加载的类，中间加载的类也不会漏掉（重复的由 `examined` 去掉）
                for name in &names {
                    match vm.set_event(
                        event_kind::CLASS_PREPARE,
                        suspend_policy::EVENT_THREAD,
                        &[Modifier::ClassMatch(name.clone())],
                    ) {
                        Ok(request) => bp.prepare_requests.push(request),
                        Err(err) => tracing::warn!("注册异常类准备事件失败: {err:#}"),
                    }
                }
            }
            for name in &names {
                let signature = type_name_to_signature(name);
                let classes = match vm.classes_by_signature(&signature) {
                    Ok(classes) => classes,
                    Err(err) => {
                        tracing::warn!("查询已加载的异常类 {name} 失败: {err:#}");
                        continue;
                    }
                };
                for (_tag, class, status) in classes {
                    if status & CLASS_STATUS_PREPARED == 0 {
                        continue;
                    }
                    vm.remember_signature(class, &signature);
                    install_exception_class(vm, bp, class);
                }
            }
        }
    }
    Ok(())
}

/// 某一行在行号表里对应的代码位置。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LineMatch {
    /// 实际的行
    pub line: i32,
    /// 就是请求的那一行（不是挪过来的）
    pub exact: bool,
    /// `(方法, 代码下标)`
    pub locations: Vec<(u64, u64)>,
}

/// 在行号表里找某一行的代码位置。
///
/// 请求的行有代码时，每个包含这一行代码的方法（例如方法本身和同一行上的 lambda）各取最小的代码下标。
/// 没有代码时，在行范围包含这一行（或者紧跟在这一行后面开始）的方法里找下一个有代码的行。
pub(crate) fn find_locations(tables: &[(u64, Rc<LineTable>)], line: i32) -> Option<LineMatch> {
    let first_index = |table: &LineTable, line: i32| {
        table
            .lines
            .iter()
            .filter(|(_, l)| *l == line)
            .map(|(code, _)| *code)
            .min()
    };
    let exact: Vec<(u64, u64)> = tables
        .iter()
        .filter_map(|(method, table)| first_index(table, line).map(|code| (*method, code)))
        .collect();
    if !exact.is_empty() {
        return Some(LineMatch {
            line,
            exact: true,
            locations: exact,
        });
    }
    let mut best: Option<(i32, u64)> = None;
    for (method, table) in tables {
        let Some((min, max)) = table.line_range() else {
            continue;
        };
        // 方法声明那一行（或者它上面的注解）：挪到方法体的第一行
        let contains = min <= line && line <= max;
        let just_before = min > line && min - line <= 2;
        if !contains && !just_before {
            continue;
        }
        let next = table
            .lines
            .iter()
            .map(|(_, l)| *l)
            .filter(|l| *l > line)
            .min();
        if let Some(next) = next {
            if best.is_none_or(|(b, _)| next < b) {
                best = Some((next, *method));
            }
        }
    }
    let (next, method) = best?;
    let table = &tables.iter().find(|(m, _)| *m == method)?.1;
    Some(LineMatch {
        line: next,
        exact: false,
        locations: vec![(method, first_index(table, next)?)],
    })
}

/// 在一个类里给这个源文件的断点装上 JDWP 断点请求，返回状态变化了的断点下标。
fn install_class(vm: &Vm, source: &mut SourceBreakpoints, class: u64) -> Vec<usize> {
    if source.examined.contains(&class) {
        return Vec::new();
    }
    source.examined.push(class);
    // 同名的类可能来自另一个源文件（比如测试目录里的同名类）
    if let Ok(Some(file)) = vm.source_file(class) {
        if file != source.classes.file_name {
            return Vec::new();
        }
    }
    let methods = match vm.methods(class) {
        Ok(methods) => methods,
        Err(err) => {
            tracing::debug!("读取类 {class} 的方法失败: {err:#}");
            return Vec::new();
        }
    };
    let tables: Vec<(u64, Rc<LineTable>)> = methods
        .iter()
        .filter_map(|m| Some((m.id, vm.line_table(class, m.id).ok()?)))
        .filter(|(_, table)| !table.lines.is_empty())
        .collect();
    let mut changed = Vec::new();
    for (i, bp) in source.breakpoints.iter_mut().enumerate() {
        let Some(LineMatch {
            line,
            exact,
            locations,
        }) = find_locations(&tables, bp.line)
        else {
            continue;
        };
        if !exact && !bp.requests.is_empty() {
            continue;
        }
        if exact && bp.moved {
            for request in bp.requests.drain(..) {
                let _ = vm.clear_event(event_kind::BREAKPOINT, request);
            }
            bp.moved = false;
            bp.actual_line = None;
        }
        let before = bp.requests.len();
        for (method, index) in locations {
            let location = Location {
                type_tag: 1,
                class,
                method,
                index,
            };
            let policy = if bp.suspend_thread {
                suspend_policy::EVENT_THREAD
            } else {
                suspend_policy::ALL
            };
            match vm.set_event(
                event_kind::BREAKPOINT,
                policy,
                &[Modifier::LocationOnly(location)],
            ) {
                Ok(request) => bp.requests.push(request),
                Err(err) => tracing::warn!("设置断点失败: {err:#}"),
            }
        }
        if bp.requests.len() > before {
            if bp.actual_line.is_none() {
                bp.actual_line = Some(line);
                bp.moved = !exact;
            }
            changed.push(i);
        }
    }
    changed
}

impl Session {
    pub(crate) fn set_breakpoints(&mut self, args: &Value) -> anyhow::Result<Value> {
        let source = args.get("source").cloned().unwrap_or(Value::Null);
        let mut requested: Vec<Breakpoint> = match args.get("breakpoints").and_then(Value::as_array)
        {
            Some(list) => list
                .iter()
                .filter_map(|bp| {
                    let line = bp.get("line")?.as_i64()?;
                    let text = |key: &str| {
                        bp.get(key)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    };
                    let mut breakpoint = Breakpoint::new(self.line_from_client(line));
                    breakpoint.condition = text("condition");
                    breakpoint.hit_condition = text("hitCondition");
                    breakpoint.log_message = text("logMessage");
                    breakpoint.suspend_thread = text("suspendPolicy").as_deref() == Some("thread");
                    Some(breakpoint)
                })
                .collect(),
            None => args
                .get("lines")
                .and_then(Value::as_array)
                .map(|lines| {
                    lines
                        .iter()
                        .filter_map(Value::as_i64)
                        .map(|l| Breakpoint::new(self.line_from_client(l)))
                        .collect()
                })
                .unwrap_or_default(),
        };
        let Some(path) = source.get("path").and_then(Value::as_str) else {
            // 没有路径的源码（反编译、源码包里的）不能设置断点
            let breakpoints: Vec<Value> = requested
                .iter()
                .map(|_| {
                    json!({
                        "verified": false,
                        "message": trs!(
                            "只能在磁盘上的源文件里设置断点",
                            "Breakpoints can only be set in source files on disk"
                        ),
                    })
                })
                .collect();
            return Ok(json!({ "breakpoints": breakpoints }));
        };
        let path = std::path::PathBuf::from(path);

        if let Some(old) = self.breakpoints.remove(&path) {
            self.clear_source_requests(&old);
        }
        for bp in &mut requested {
            self.next_breakpoint_id += 1;
            bp.id = self.next_breakpoint_id;
        }
        let breakpoints = requested;
        if breakpoints.is_empty() {
            return Ok(json!({ "breakpoints": [] }));
        }
        let classes = SourceClasses::read(&path);
        self.sources
            .add_file(&classes.relative_path(), path.clone());
        self.class_sources.clear();
        self.breakpoints.insert(
            path.clone(),
            SourceBreakpoints {
                classes,
                prepare_requests: Vec::new(),
                breakpoints,
                examined: Vec::new(),
            },
        );
        self.install_source(&path);
        let source = &self.breakpoints[&path];
        let result: Vec<Value> = source
            .breakpoints
            .iter()
            .map(|bp| self.breakpoint_json(bp, &path))
            .collect();
        Ok(json!({ "breakpoints": result }))
    }

    pub(crate) fn breakpoint_json(&self, bp: &Breakpoint, path: &Path) -> Value {
        let verified = !bp.requests.is_empty();
        let mut value = json!({
            "id": bp.id,
            "verified": verified,
            "line": self.line_to_client(bp.actual_line.unwrap_or(bp.line)),
            "source": { "path": path, "name": path.file_name().map(|n| n.to_string_lossy().into_owned()) },
        });
        if !verified {
            value["message"] = json!(if self.vm.is_some() {
                trs!(
                    "类还没有加载，或者这一行没有可执行的代码",
                    "The class is not loaded yet, or this line has no executable code"
                )
            } else {
                trs!(
                    "调试目标还没有启动",
                    "The debuggee has not been started yet"
                )
            });
            value["reason"] = json!("pending");
        }
        value
    }

    fn clear_source_requests(&self, source: &SourceBreakpoints) {
        let Some(vm) = &self.vm else { return };
        for &request in &source.prepare_requests {
            let _ = vm.clear_event(event_kind::CLASS_PREPARE, request);
        }
        for bp in &source.breakpoints {
            for &request in &bp.requests {
                let _ = vm.clear_event(event_kind::BREAKPOINT, request);
            }
        }
    }

    /// 给一个源文件的断点注册类准备事件，并装到已经加载的类里。
    pub(crate) fn install_source(&mut self, path: &Path) {
        let Some(vm) = self.vm.clone() else { return };
        let Some(source) = self.breakpoints.get_mut(path) else {
            return;
        };
        if source.prepare_requests.is_empty() {
            // 先注册事件再列已加载的类，中间加载的类也不会漏掉（重复的由 `examined` 去掉）
            for pattern in source.classes.class_patterns() {
                match vm.set_event(
                    event_kind::CLASS_PREPARE,
                    suspend_policy::EVENT_THREAD,
                    &[Modifier::ClassMatch(pattern)],
                ) {
                    Ok(request) => source.prepare_requests.push(request),
                    Err(err) => tracing::warn!("注册类准备事件失败: {err:#}"),
                }
            }
        }
        let classes = match vm.all_classes() {
            Ok(classes) => classes,
            Err(err) => {
                tracing::warn!("列出已加载的类失败: {err:#}");
                return;
            }
        };
        for (class, signature, status) in classes {
            if status & CLASS_STATUS_PREPARED == 0 || !signature.starts_with('L') {
                continue;
            }
            if source
                .classes
                .contains_class(&signature_to_type_name(&signature))
            {
                vm.remember_signature(class, &signature);
                install_class(&vm, source, class);
            }
        }
    }

    /// 类被替换后重新装断点：JDWP 替换类时会删掉类里的断点，新版本的行号表也可能变了。
    /// 涉及这些类的源文件把断点全部重装一遍，并告诉客户端断点的新状态。
    pub(crate) fn reinstall_breakpoints(&mut self, classes: &[u64]) {
        let Some(vm) = self.vm.clone() else { return };
        let paths: Vec<std::path::PathBuf> = self
            .breakpoints
            .iter()
            .filter(|(_, source)| source.examined.iter().any(|c| classes.contains(c)))
            .map(|(path, _)| path.clone())
            .collect();
        for path in paths {
            let Some(source) = self.breakpoints.get_mut(&path) else {
                continue;
            };
            for bp in &mut source.breakpoints {
                for request in bp.requests.drain(..) {
                    let _ = vm.clear_event(event_kind::BREAKPOINT, request);
                }
                bp.actual_line = None;
                bp.moved = false;
            }
            source.examined.clear();
            self.install_source(&path);
            let source = &self.breakpoints[&path];
            let events: Vec<Value> = source
                .breakpoints
                .iter()
                .map(|bp| json!({ "reason": "changed", "breakpoint": self.breakpoint_json(bp, &path) }))
                .collect();
            for body in events {
                self.out.event("breakpoint", body);
            }
        }
    }

    pub(crate) fn on_class_prepare(&mut self, class: u64, class_name: &str) {
        let Some(vm) = self.vm.clone() else { return };
        let mut changed = Vec::new();
        for (path, source) in self.breakpoints.iter_mut() {
            if !source.classes.contains_class(class_name) {
                continue;
            }
            for i in install_class(&vm, source, class) {
                changed.push((path.clone(), i));
            }
        }
        for (path, i) in changed {
            let body = json!({
                "reason": "changed",
                "breakpoint": self.breakpoint_json(&self.breakpoints[&path].breakpoints[i], &path),
            });
            self.out.event("breakpoint", body);
        }
        let mut exception_changed = Vec::new();
        for (i, bp) in self.exception_breakpoints.iter_mut().enumerate() {
            if !bp.matches_class(class_name) {
                continue;
            }
            if install_exception_class(&vm, bp, class) {
                exception_changed.push(i);
            }
        }
        for i in exception_changed {
            let body = json!({
                "reason": "changed",
                "breakpoint": self.exception_breakpoint_json(&self.exception_breakpoints[i]),
            });
            self.out.event("breakpoint", body);
        }
    }

    // ---------------------------------------------------------------
    // 异常断点
    // ---------------------------------------------------------------

    pub(crate) fn set_exception_breakpoints(&mut self, args: &Value) -> anyhow::Result<Value> {
        let mut filters: Vec<String> = args
            .get("filters")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(options) = args.get("filterOptions").and_then(Value::as_array) {
            filters.extend(
                options
                    .iter()
                    .filter_map(|o| o.get("filterId").and_then(Value::as_str))
                    .map(str::to_owned),
            );
        }
        let mut exception_breakpoints = parse_exception_options(args)?;

        for bp in &mut exception_breakpoints {
            self.next_breakpoint_id += 1;
            bp.id = self.next_breakpoint_id;
        }

        let caught = filters.iter().any(|f| f == "caught");
        let uncaught = filters.iter().any(|f| f == "uncaught");
        // 过滤器没变就留着原来的请求：换成新请求会让它已经发出的事件被当成过期事件丢掉
        let keep_filter_request =
            self.exception_filters == (caught, uncaught) && self.exception_request.is_some();
        self.clear_exception_requests(keep_filter_request, &exception_breakpoints);
        self.exception_filters = (caught, uncaught);
        self.exception_breakpoints = exception_breakpoints;
        if self.vm.is_some() {
            if !keep_filter_request {
                self.apply_filter_request()?;
            }
            self.install_exception_breakpoints()?;
            if keep_filter_request {
                // 留着的过滤器请求不发命令：发一个无副作用的命令等回复，连接断开时和换请求时一样报错
                self.vm()?.version()?;
            }
        }
        let mut breakpoints: Vec<Value> = filters
            .iter()
            .map(|_| json!({ "verified": true }))
            .collect();
        breakpoints.extend(
            self.exception_breakpoints
                .iter()
                .map(|bp| self.exception_breakpoint_json(bp)),
        );
        Ok(json!({ "breakpoints": breakpoints }))
    }

    pub(crate) fn apply_exception_requests(&mut self) -> anyhow::Result<()> {
        // 新连接：上一个连接留下的请求 ID 在这里没有意义
        self.retired_filter_requests.clear();
        self.retired_option_requests.clear();
        self.apply_filter_request()?;
        self.install_exception_breakpoints()
    }

    /// 重装 `caught` / `uncaught` 过滤器对应的请求。
    fn apply_filter_request(&mut self) -> anyhow::Result<()> {
        let vm = self.vm()?;
        if let Some(request) = self.exception_request.take() {
            let _ = vm.clear_event(event_kind::EXCEPTION, request);
        }
        let (caught, uncaught) = self.exception_filters;
        if caught || uncaught {
            let request = vm.set_event(
                event_kind::EXCEPTION,
                suspend_policy::ALL,
                &[Modifier::ExceptionOnly {
                    class: 0,
                    caught,
                    uncaught,
                }],
            )?;
            self.exception_request = Some(request);
        }
        Ok(())
    }

    fn install_exception_breakpoints(&mut self) -> anyhow::Result<()> {
        let vm = self.vm()?;
        for bp in &mut self.exception_breakpoints {
            install_exception_breakpoint(&vm, bp)?;
        }
        Ok(())
    }

    /// `new` 是接下来要装的设置（已分配 ID）。
    fn clear_exception_requests(&mut self, keep_filter_request: bool, new: &[ExceptionBreakpoint]) {
        let Some(vm) = &self.vm else {
            self.exception_request = None;
            self.retired_filter_requests.clear();
            self.retired_option_requests.clear();
            for bp in &mut self.exception_breakpoints {
                bp.reset();
            }
            return;
        };
        if !keep_filter_request {
            if let Some(request) = self.exception_request.take() {
                // 清除失败时旧请求可能还在，之后发出的事件不算换掉之前的
                if vm.clear_event(event_kind::EXCEPTION, request).is_ok() {
                    self.retired_filter_requests.push(request);
                }
            }
        }
        // 新设置里有完全相同的一项时，清除成功的请求记为换掉的请求、归到那一项，之前换掉的也改归那一项；
        // 换掉之前 JVM 已经发出的事件可以照新设置补停。和过滤器一样，假定同一连接里清掉的请求 ID 不会再分配
        let pairs = pair_identical_entries(&self.exception_breakpoints, new);
        let mut retired_options = Vec::new();
        for (bp, same) in self.exception_breakpoints.iter_mut().zip(pairs) {
            for request in bp.prepare_requests.drain(..) {
                let _ = vm.clear_event(event_kind::CLASS_PREPARE, request);
            }
            for request in bp.requests.drain(..) {
                let cleared = vm.clear_event(event_kind::EXCEPTION, request).is_ok();
                if let (true, Some(id)) = (cleared, same) {
                    retired_options.push((request, id));
                }
            }
            if let Some(id) = same {
                retired_options.extend(
                    self.retired_option_requests
                        .iter()
                        .filter(|(_, owner)| *owner == bp.id)
                        .map(|(request, _)| (*request, id)),
                );
            }
            bp.examined.clear();
        }
        self.retired_option_requests = retired_options;
    }

    pub(crate) fn exception_breakpoint_json(&self, bp: &ExceptionBreakpoint) -> Value {
        if !bp.is_active() || !bp.requests.is_empty() {
            return json!({
                "id": bp.id,
                "verified": true,
            });
        }
        if matches!(&bp.target, ExceptionTarget::Classes(names) if names.is_empty()) {
            return json!({
                "id": bp.id,
                "verified": false,
            });
        }
        json!({
            "id": bp.id,
            "verified": false,
            "reason": "pending",
            "message": if self.vm.is_some() {
                trs!(
                    "异常类还没有加载",
                    "The exception class is not loaded yet"
                )
            } else {
                trs!(
                    "调试目标还没有启动",
                    "The debuggee has not been started yet"
                )
            },
        })
    }

    pub(crate) fn owns_exception_request(&self, request: i32) -> bool {
        self.exception_request == Some(request)
            || self
                .exception_breakpoints
                .iter()
                .any(|bp| bp.requests.contains(&request))
    }

    /// 换掉的过滤器请求发出的事件是否仍符合当前过滤器。
    pub(crate) fn retired_filter_matches(&self, request: i32, caught: bool) -> bool {
        let (want_caught, want_uncaught) = self.exception_filters;
        self.retired_filter_requests.contains(&request)
            && if caught { want_caught } else { want_uncaught }
    }

    /// 换掉的选项请求发出的事件：对应的新项已经装上请求时返回它的断点 ID。
    pub(crate) fn retired_option_hit(&self, request: i32) -> Option<i64> {
        let (_, id) = self
            .retired_option_requests
            .iter()
            .find(|(retired, _)| *retired == request)?;
        self.exception_breakpoints
            .iter()
            .any(|bp| bp.id == *id && !bp.requests.is_empty())
            .then_some(*id)
    }

    pub(crate) fn exception_hit_ids(&self, request: i32) -> Vec<i64> {
        self.exception_breakpoints
            .iter()
            .filter(|bp| bp.requests.contains(&request))
            .map(|bp| bp.id)
            .collect()
    }

    /// 断点命中：检查条件和命中次数，日志断点输出消息。需要停下时返回断点 ID。
    pub(crate) fn on_breakpoint(
        &mut self,
        request: i32,
        thread: u64,
        _location: &Location,
    ) -> Option<i64> {
        let (path, index) = self.breakpoints.iter().find_map(|(path, source)| {
            source
                .breakpoints
                .iter()
                .position(|bp| bp.requests.contains(&request))
                .map(|i| (path.clone(), i))
        })?;
        let bp = &self.breakpoints[&path].breakpoints[index];
        let (condition, hit_condition, log_message) = (
            bp.condition.clone(),
            bp.hit_condition.clone(),
            bp.log_message.clone(),
        );
        if let Some(condition) = condition {
            match self.eval_condition(thread, &condition) {
                Ok(true) => {}
                Ok(false) => return None,
                Err(err) => {
                    // 求值失败时停下来，让用户看到问题
                    self.out.output(
                        "console",
                        &tr!(
                            "条件断点 `{condition}` 求值失败: {err:#}\n",
                            "Failed to evaluate the breakpoint condition `{condition}`: {err:#}\n"
                        ),
                    );
                }
            }
        }
        let bp = &mut self.breakpoints.get_mut(&path)?.breakpoints[index];
        bp.hits += 1;
        let (hits, id) = (bp.hits, bp.id);
        if let Some(hit_condition) = hit_condition {
            match eval::hit_condition_met(&hit_condition, hits) {
                Ok(true) => {}
                Ok(false) => return None,
                Err(err) => self.out.output("console", &format!("{err}\n")),
            }
        }
        if let Some(message) = log_message {
            let text = self.interpolate_log_message(thread, &message);
            self.out.output("console", &format!("{text}\n"));
            return None;
        }
        Some(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(lines: &[(u64, i32)]) -> Rc<LineTable> {
        Rc::new(LineTable {
            lines: lines.to_vec(),
        })
    }

    #[test]
    fn exact_and_moved_lines() {
        // 方法 1：第 10~14 行；方法 2（lambda）：第 12 行
        let tables = vec![
            (1, table(&[(0, 10), (4, 12), (9, 14), (2, 12)])),
            (2, table(&[(0, 12), (5, 12)])),
        ];
        let found = |line, exact, locations: Vec<(u64, u64)>| {
            Some(LineMatch {
                line,
                exact,
                locations,
            })
        };
        assert_eq!(
            find_locations(&tables, 12),
            found(12, true, vec![(1, 2), (2, 0)])
        );
        // 第 11 行没有代码：挪到第 12 行
        assert_eq!(find_locations(&tables, 11), found(12, false, vec![(1, 2)]));
        // 方法声明行（方法体从第 10 行开始）
        assert_eq!(find_locations(&tables, 9), found(10, false, vec![(1, 0)]));
        // 远离任何方法
        assert_eq!(find_locations(&tables, 3), None);
        assert_eq!(find_locations(&tables, 20), None);
    }

    #[test]
    fn exception_break_mode_maps_to_caught_and_uncaught() {
        assert_eq!(ExceptionBreakMode::Never.to_flags(), (false, false));
        assert_eq!(ExceptionBreakMode::Always.to_flags(), (true, true));
        assert_eq!(ExceptionBreakMode::Unhandled.to_flags(), (false, true));
        assert_eq!(ExceptionBreakMode::UserUnhandled.to_flags(), (false, true));
    }

    #[test]
    fn parses_exception_options_paths_and_modes() {
        // 省略或 null 时为空
        assert!(parse_exception_options(&json!({})).unwrap().is_empty());
        assert!(
            parse_exception_options(&json!({ "exceptionOptions": null }))
                .unwrap()
                .is_empty()
        );

        // 省略 path / 空 path -> All；多段 path 展平、去空白并去重
        let parsed = parse_exception_options(&json!({
            "exceptionOptions": [
                { "breakMode": "always" },
                { "path": [], "breakMode": "unhandled" },
                {
                    "path": [
                        { "names": [" java.lang.IllegalStateException ", "", "demo.MyException"] },
                        { "names": ["demo.MyException", "demo.OtherException"] }
                    ],
                    "breakMode": "userUnhandled"
                },
                {
                    "path": [{ "names": ["demo.IgnoredException"] }],
                    "breakMode": "never"
                },
                {
                    "path": [{ "names": [] }],
                    "breakMode": "always"
                }
            ]
        }))
        .unwrap();

        assert_eq!(parsed.len(), 5);
        assert_eq!(parsed[0].target, ExceptionTarget::All);
        assert_eq!((parsed[0].caught, parsed[0].uncaught), (true, true));
        assert!(parsed[0].is_active());

        assert_eq!(parsed[1].target, ExceptionTarget::All);
        assert_eq!((parsed[1].caught, parsed[1].uncaught), (false, true));

        assert_eq!(
            parsed[2].target,
            ExceptionTarget::Classes(vec![
                "java.lang.IllegalStateException".to_owned(),
                "demo.MyException".to_owned(),
                "demo.OtherException".to_owned(),
            ])
        );
        assert_eq!((parsed[2].caught, parsed[2].uncaught), (false, true));
        assert!(parsed[2].matches_class("demo.MyException"));
        assert!(!parsed[2].matches_class("demo.UnknownException"));

        assert_eq!(
            parsed[3].target,
            ExceptionTarget::Classes(vec!["demo.IgnoredException".to_owned()])
        );
        assert_eq!((parsed[3].caught, parsed[3].uncaught), (false, false));
        assert!(!parsed[3].is_active());

        assert_eq!(parsed[4].target, ExceptionTarget::Classes(Vec::new()));
    }

    #[test]
    fn rejects_invalid_exception_options() {
        // 未知 breakMode
        let err = parse_exception_options(&json!({
            "exceptionOptions": [{ "breakMode": "unknown" }]
        }))
        .unwrap_err();
        assert!(err.to_string().contains("exceptionOptions"), "{err}");

        // 不支持 negate: true
        let err = parse_exception_options(&json!({
            "exceptionOptions": [{
                "path": [{ "negate": true, "names": ["java.lang.Exception"] }],
                "breakMode": "always"
            }]
        }))
        .unwrap_err();
        assert!(err.to_string().contains("negate"), "{err}");
    }

    #[test]
    fn retired_filter_events_follow_current_filters() {
        let mut session = Session::new(crate::protocol::Output::new(Box::new(|_| {})));
        session.retired_filter_requests.push(7);
        session.exception_filters = (true, false);
        assert!(session.retired_filter_matches(7, true));
        assert!(!session.retired_filter_matches(7, false));
        assert!(!session.retired_filter_matches(8, true));
        session.exception_filters = (false, true);
        assert!(!session.retired_filter_matches(7, true));
        assert!(session.retired_filter_matches(7, false));
        // 没有连接时清掉，之后的连接不会认错
        session.clear_exception_requests(false, &[]);
        assert!(!session.retired_filter_matches(7, false));
    }

    #[test]
    fn pairs_each_old_entry_with_one_identical_new_entry() {
        let parse = |options: Value, first_id: i64| {
            let mut bps = parse_exception_options(&json!({ "exceptionOptions": options })).unwrap();
            for (i, bp) in bps.iter_mut().enumerate() {
                bp.id = first_id + i as i64;
            }
            bps
        };
        let rt = json!({ "path": [{ "names": ["demo.E"] }], "breakMode": "always" });
        let old = parse(
            json!([rt, rt, { "breakMode": "always" }, { "breakMode": "never" }, { "breakMode": "unhandled" }]),
            1,
        );
        let new = parse(
            json!([{ "breakMode": "never" }, { "breakMode": "always" }, rt, { "path": [{ "names": ["demo.F"] }], "breakMode": "always" }]),
            10,
        );
        // 重复的旧项只有第一个配上；不生效的项、目标或停法不同的项都不配
        assert_eq!(
            pair_identical_entries(&old, &new),
            vec![Some(12), None, Some(11), None, None]
        );
    }

    #[test]
    fn retired_option_events_follow_the_installed_entry() {
        let mut session = Session::new(crate::protocol::Output::new(Box::new(|_| {})));
        let mut bp = parse_exception_options(&json!({
            "exceptionOptions": [{ "path": [{ "names": ["demo.E"] }], "breakMode": "always" }]
        }))
        .unwrap()
        .remove(0);
        bp.id = 3;
        session.exception_breakpoints = vec![bp];
        session.retired_option_requests.push((7, 3));
        // 新项还没装上请求：不停
        assert_eq!(session.retired_option_hit(7), None);
        session.exception_breakpoints[0].requests.push(9);
        assert_eq!(session.retired_option_hit(7), Some(3));
        assert_eq!(session.retired_option_hit(8), None);
        // 没有连接时清掉，之后的连接不会认错
        session.clear_exception_requests(false, &[]);
        assert!(session.retired_option_requests.is_empty());
    }
}
