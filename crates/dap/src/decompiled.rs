//! 没有源码包的库类：从类路径上的 jar（或 JDK）里找到 class 文件，反编译成源码显示，
//! 并把栈帧对到反编译文本里方法的声明。

use std::{
    cell::{OnceCell, RefCell},
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    thread::JoinHandle,
};

use base_db::JdkInfo;
use classfile::{ClassContainer, JarContainer};
use decompiler::{ClassEnv, DeclLine, DecompileStats};

use crate::sources::entry_names;

/// 一个最外层类（连同它的成员类）的反编译结果。
#[derive(Debug)]
pub(crate) struct Decompiled {
    pub text: String,
    /// class 文件所在的 jar 或 JDK 镜像
    pub container: PathBuf,
    decls: Vec<DeclLine>,
}

impl Decompiled {
    /// `class`（二进制名）里第一个满足条件的声明；`matches` 的参数是方法的名字和描述符，
    /// 类声明本身是 `None`。
    fn find(&self, class: &str, matches: impl Fn(Option<(&str, &str)>) -> bool) -> Option<i32> {
        self.decls
            .iter()
            .find(|decl| {
                let method = decl.method.as_ref();
                decl.class == class && matches(method.map(|(n, d)| (n.as_str(), d.as_str())))
            })
            .map(|decl| decl.line as i32)
    }

    /// 栈帧所在的方法在反编译文本里的行：方法的声明；lambda 用写着它的方法；都没有时
    /// （匿名类、合成方法）用类的声明，匿名类没有声明，用外层类的。
    pub fn line_of(&self, class_name: &str, method: Option<(&str, &str)>) -> i32 {
        let class = class_name.replace('.', "/");
        let in_method = method.and_then(|(name, descriptor)| {
            self.find(&class, |m| m == Some((name, descriptor)))
                .or_else(|| {
                    let owner = lambda_owner(name)?;
                    self.find(&class, |m| m.is_some_and(|(n, _)| n == owner))
                })
        });
        if let Some(line) = in_method {
            return line;
        }
        let mut name = class.as_str();
        loop {
            if let Some(line) = self.find(name, |m| m.is_none()) {
                return line;
            }
            match name.rfind('$') {
                Some(dollar) => name = &name[..dollar],
                None => return 1,
            }
        }
    }
}

/// `lambda$run$0` → `run`；构造器和静态初始化块里的 lambda 叫 `lambda$new$0`、`lambda$static$0`。
fn lambda_owner(method: &str) -> Option<&str> {
    let (owner, _) = method.strip_prefix("lambda$")?.rsplit_once('$')?;
    Some(match owner {
        "new" => "<init>",
        "static" => "<clinit>",
        owner => owner,
    })
}

/// 包名（`org/demo`）→ 有这个包的 jar 的下标，按类路径顺序。
type PackageIndex = HashMap<String, Vec<usize>>;

/// 调试目标类路径上的 jar 和 JDK 里的类。
#[derive(Default)]
pub(crate) struct LibraryClasses {
    jars: Vec<PathBuf>,
    jdk: Option<JdkInfo>,
    /// 和源码包的索引一样在后台线程里建，第一次用到时等它建完
    building: RefCell<Option<JoinHandle<PackageIndex>>>,
    index: OnceCell<PackageIndex>,
    opened: RefCell<HashMap<usize, Rc<JarContainer>>>,
    jdk_containers: OnceCell<Vec<Arc<dyn ClassContainer>>>,
    exists: RefCell<HashMap<String, bool>>,
    /// 最外层类的二进制名 → 反编译结果；`None` 是找不到 class 文件或者读不懂
    decompiled: RefCell<HashMap<String, Option<Rc<Decompiled>>>>,
}

impl LibraryClasses {
    pub fn new(jars: Vec<PathBuf>, jdk: Option<JdkInfo>) -> LibraryClasses {
        let building = (!jars.is_empty())
            .then(|| {
                let jars = jars.clone();
                std::thread::Builder::new()
                    .name("library-package-index".to_owned())
                    .spawn(move || package_index(&jars))
                    .ok()
            })
            .flatten();
        LibraryClasses {
            jars,
            jdk,
            building: RefCell::new(building),
            ..LibraryClasses::default()
        }
    }

    fn index(&self) -> &PackageIndex {
        self.index
            .get_or_init(|| match self.building.borrow_mut().take() {
                Some(handle) => handle.join().unwrap_or_default(),
                None => package_index(&self.jars),
            })
    }

    fn jar(&self, idx: usize) -> Rc<JarContainer> {
        Rc::clone(
            self.opened
                .borrow_mut()
                .entry(idx)
                .or_insert_with(|| Rc::new(JarContainer::new(self.jars[idx].clone()))),
        )
    }

    /// 类（二进制名）的字节和它所在的容器：先按类路径顺序找 jar，再找 JDK。
    fn read(&self, binary_name: &str) -> Option<(PathBuf, Vec<u8>)> {
        let package = classfile::package_of(binary_name);
        let from_jar = self
            .index()
            .get(package)
            .into_iter()
            .flatten()
            .find_map(|&idx| {
                Some((
                    self.jars[idx].clone(),
                    self.jar(idx).read_class(binary_name)?,
                ))
            });
        from_jar.or_else(|| {
            self.jdk_containers
                .get_or_init(|| {
                    self.jdk
                        .as_ref()
                        .map(|jdk| project_model::jdk_containers(jdk, None))
                        .unwrap_or_default()
                })
                .iter()
                .find_map(|c| Some((c.path().to_path_buf(), c.read_class(binary_name)?)))
        })
    }

    /// 类（Java 名字，`demo.Outer$Inner`）所在的 jar 或 JDK 镜像。
    pub fn container_of(&self, class_name: &str) -> Option<PathBuf> {
        let name = outermost(class_name)?;
        if let Some(found) = self.decompiled.borrow().get(&name) {
            return found.as_ref().map(|d| d.container.clone());
        }
        Some(self.read(&name)?.0)
    }

    /// 反编译类（Java 名字）的最外层类。
    pub fn decompile(&self, class_name: &str) -> Option<Rc<Decompiled>> {
        let name = outermost(class_name)?;
        if let Some(found) = self.decompiled.borrow().get(&name) {
            return found.clone();
        }
        let found = self.read(&name).and_then(|(container, bytes)| {
            let mut stats = DecompileStats::default();
            match decompiler::decompile_class_with_lines(&bytes, self, &mut stats) {
                Ok((text, decls)) => Some(Rc::new(Decompiled {
                    text,
                    container,
                    decls,
                })),
                Err(err) => {
                    tracing::warn!("无法反编译 {name}: {err}");
                    None
                }
            }
        });
        self.decompiled.borrow_mut().insert(name, found.clone());
        found
    }
}

impl ClassEnv for LibraryClasses {
    fn class_bytes(&self, binary_name: &str) -> Option<Vec<u8>> {
        Some(self.read(binary_name)?.1)
    }

    fn class_exists(&self, binary_name: &str) -> bool {
        if let Some(&exists) = self.exists.borrow().get(binary_name) {
            return exists;
        }
        let exists = self.read(binary_name).is_some();
        self.exists
            .borrow_mut()
            .insert(binary_name.to_owned(), exists);
        exists
    }
}

/// 最外层类的二进制名：`demo.Outer$Inner` → `demo/Outer`。JVM 里生成的类
/// （`$Proxy12`、隐藏类 `Main$$Lambda/0x…`）去掉后缀后是宿主类或者空。
pub(crate) fn outermost(class_name: &str) -> Option<String> {
    let name = class_name.replace('.', "/");
    let start = name.rfind('/').map_or(0, |i| i + 1);
    let end = name[start..].find('$').map_or(name.len(), |i| start + i);
    (end > start).then(|| name[..end].to_owned())
}

fn package_index(jars: &[PathBuf]) -> PackageIndex {
    let mut index = PackageIndex::new();
    for (i, jar) in jars.iter().enumerate() {
        for name in jar_entries(jar) {
            let Some(class) = name.strip_suffix(".class") else {
                continue;
            };
            let package = classfile::package_of(class);
            match index.get_mut(package) {
                Some(jars) if jars.last() == Some(&i) => {}
                Some(jars) => jars.push(i),
                None => {
                    index.insert(package.to_owned(), vec![i]);
                }
            }
        }
    }
    index
}

fn jar_entries(jar: &Path) -> Vec<String> {
    entry_names(jar).unwrap_or_else(|_| JarContainer::new(jar.to_path_buf()).class_names())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_map_to_declarations() {
        let decl = |class: &str, method: Option<(&str, &str)>, line| DeclLine {
            class: class.to_owned(),
            method: method.map(|(n, d)| (n.to_owned(), d.to_owned())),
            line,
        };
        let decompiled = Decompiled {
            text: String::new(),
            container: PathBuf::new(),
            decls: vec![
                decl("demo/Outer", None, 3),
                decl("demo/Outer", Some(("<init>", "()V")), 5),
                decl("demo/Outer", Some(("run", "()V")), 9),
                decl("demo/Outer", Some(("run", "(I)V")), 14),
                decl("demo/Outer$Inner", None, 20),
            ],
        };
        let line = |class, name, desc| decompiled.line_of(class, Some((name, desc)));
        assert_eq!(line("demo.Outer", "run", "(I)V"), 14);
        assert_eq!(line("demo.Outer", "lambda$run$0", "()V"), 9);
        assert_eq!(line("demo.Outer", "lambda$new$1", "()V"), 5);
        // 没有写出来的方法：类的声明；匿名类：外层类的声明
        assert_eq!(line("demo.Outer", "access$000", "()V"), 3);
        assert_eq!(line("demo.Outer$Inner", "<init>", "()V"), 20);
        assert_eq!(line("demo.Outer$1", "run", "()V"), 3);
        assert_eq!(line("demo.Other", "run", "()V"), 1);
    }

    #[test]
    fn outermost_class_names() {
        let name = |s| outermost(s);
        assert_eq!(name("demo.Outer$Inner$1").as_deref(), Some("demo/Outer"));
        assert_eq!(name("Main").as_deref(), Some("Main"));
        assert_eq!(name("jdk.proxy1.$Proxy12"), None);
    }
}
