//! JDK 运行时镜像（jimage，`$JAVA_HOME/lib/modules`）的只读解析。
//!
//! 文件布局（按 OpenJDK `imageFile.hpp`，本实现尚未对着真实镜像验证）：
//!
//! ```text
//! header        7 × u32：magic, version, flags, resource_count, table_length,
//!                         locations_size, strings_size
//! redirect      table_length × i32
//! offsets       table_length × u32   每个资源的 location 属性在 locations 区的偏移
//! locations     locations_size 字节  属性流
//! strings       strings_size 字节    以 NUL 结尾的字符串表
//! resources     紧随其后
//! ```
//!
//! location 属性流：每个属性一个头字节 `(kind << 3) | (len - 1)`，后跟 `len` 字节大端数值；
//! kind 为 0 表示结束。
//!
//! `jlink --compress` 生成的镜像里资源是压缩过的：内容前面是一层或多层 29 字节的压缩头
//! （magic `0xCAFEFAFA`、压缩后大小 u64、原始大小 u64、解压器名在字符串表里的偏移 u32、
//! 配置偏移 u32、是否末层 u8，按镜像字节序），解压器有 `zip`（zlib）和 `compact-cp`
//! （常量池字符串共享）两种。

use std::{borrow::Cow, fs::File, io, path::Path};

use memmap2::Mmap;
use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::{summarize_class, ClassSummary};

const MAGIC: u32 = 0xCAFE_DADA;
const HEADER_SIZE: usize = 28;

const ATTR_END: u8 = 0;
const ATTR_MODULE: u8 = 1;
const ATTR_PARENT: u8 = 2;
const ATTR_BASE: u8 = 3;
const ATTR_EXTENSION: u8 = 4;
const ATTR_OFFSET: u8 = 5;
const ATTR_COMPRESSED: u8 = 6;
const ATTR_UNCOMPRESSED: u8 = 7;

const COMPRESSED_MAGIC: u32 = 0xCAFE_FAFA;
const COMPRESSED_HEADER_SIZE: usize = 29;

#[derive(Clone, Copy)]
struct Resource {
    offset: u64,
    compressed: u64,
    uncompressed: u64,
}

pub struct JImage {
    mmap: Mmap,
    little_endian: bool,
    /// 字符串表在文件里的起始偏移
    strings_start: usize,
    /// 资源区在文件里的起始偏移（也是字符串表的结束位置）
    data_start: usize,
    classes: FxHashMap<String, Resource>,
    /// 各模块的 `module-info.class`：（模块名, 资源）
    module_infos: Vec<(String, Resource)>,
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

impl JImage {
    pub fn open(path: &Path) -> io::Result<JImage> {
        let file = File::open(path)?;
        // SAFETY: 镜像文件是 JDK 安装的一部分，运行期间不会被修改；
        // 即便被外部截断，后续访问也都经过边界检查的切片。
        let mmap = unsafe { Mmap::map(&file)? };
        let data: &[u8] = &mmap;
        if data.len() < HEADER_SIZE {
            return Err(invalid("jimage 文件过短"));
        }

        let raw_magic = [data[0], data[1], data[2], data[3]];
        let little_endian = if u32::from_le_bytes(raw_magic) == MAGIC {
            true
        } else if u32::from_be_bytes(raw_magic) == MAGIC {
            false
        } else {
            return Err(invalid("jimage 魔数不对"));
        };
        let u32_at = |pos: usize| -> io::Result<u32> {
            let b = data
                .get(pos..pos + 4)
                .ok_or_else(|| invalid("jimage 越界"))?;
            let b = [b[0], b[1], b[2], b[3]];
            Ok(if little_endian {
                u32::from_le_bytes(b)
            } else {
                u32::from_be_bytes(b)
            })
        };

        let table_length = u32_at(16)? as usize;
        let locations_size = u32_at(20)? as usize;
        let strings_size = u32_at(24)? as usize;

        let redirect_start = HEADER_SIZE;
        let offsets_start = redirect_start + table_length * 4;
        let locations_start = offsets_start + table_length * 4;
        let strings_start = locations_start + locations_size;
        let data_start = strings_start + strings_size;
        if data_start > data.len() {
            return Err(invalid("jimage 索引区越界"));
        }
        let locations = &data[locations_start..strings_start];
        let strings = &data[strings_start..data_start];

        let string_at = |offset: u64| -> Option<&str> {
            let tail = strings.get(offset as usize..)?;
            let end = tail.iter().position(|b| *b == 0)?;
            std::str::from_utf8(&tail[..end]).ok()
        };

        let mut classes = FxHashMap::default();
        let mut module_infos = Vec::new();
        for i in 0..table_length {
            let loc_offset = u32_at(offsets_start + i * 4)? as usize;
            let Some(mut attrs) = locations.get(loc_offset..) else {
                continue;
            };

            let mut values = [0u64; 8];
            while let Some((&head, rest)) = attrs.split_first() {
                let kind = head >> 3;
                if kind == ATTR_END || kind as usize >= values.len() {
                    break;
                }
                let len = (head & 0x7) as usize + 1;
                let Some(bytes) = rest.get(..len) else { break };
                values[kind as usize] = bytes.iter().fold(0u64, |acc, b| (acc << 8) | *b as u64);
                attrs = &rest[len..];
            }

            let (Some(module), Some(parent), Some(base), Some(extension)) = (
                string_at(values[ATTR_MODULE as usize]),
                string_at(values[ATTR_PARENT as usize]),
                string_at(values[ATTR_BASE as usize]),
                string_at(values[ATTR_EXTENSION as usize]),
            ) else {
                continue;
            };
            // `/modules`、`/packages` 下的是元数据条目，不是类
            if extension != "class"
                || module.is_empty()
                || module == "modules"
                || module == "packages"
            {
                continue;
            }
            let resource = Resource {
                offset: values[ATTR_OFFSET as usize],
                compressed: values[ATTR_COMPRESSED as usize],
                uncompressed: values[ATTR_UNCOMPRESSED as usize],
            };
            if parent.is_empty() && base == "module-info" {
                module_infos.push((module.to_owned(), resource));
                continue;
            }
            let binary_name = if parent.is_empty() {
                base.to_owned()
            } else {
                format!("{parent}/{base}")
            };
            classes.entry(binary_name).or_insert(resource);
        }

        let image = JImage {
            mmap,
            little_endian,
            strings_start,
            data_start,
            classes,
            module_infos,
        };
        // 读不出 `Object` 说明资源用了不认识的压缩方式或镜像已损坏：让打开失败，
        // 调用方会改用 `ct.sym` 等其它来源，而不是得到一个所有类都读不出的容器。
        if image.classes.contains_key("java/lang/Object")
            && image.read_class("java/lang/Object").is_none()
        {
            return Err(invalid("jimage 资源无法读取（不支持的压缩方式？）"));
        }
        Ok(image)
    }

    /// 各模块 `module-info.class` 的内容。
    pub fn module_infos(&self) -> Vec<Vec<u8>> {
        self.module_infos
            .iter()
            .filter_map(|(_, resource)| self.read_resource(resource))
            .collect()
    }

    /// 按模块名读取 `module-info.class`。
    pub fn module_info(&self, name: &str) -> Option<Vec<u8>> {
        self.module_infos
            .iter()
            .find(|(module, _)| module == name || module.replace('/', ".") == name)
            .and_then(|(_, resource)| self.read_resource(resource))
    }

    pub fn class_names(&self) -> impl Iterator<Item = &str> {
        self.classes.keys().map(String::as_str)
    }

    pub fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
        let resource = self.classes.get(binary_name)?;
        self.read_resource(resource)
    }

    pub(crate) fn class_summaries(&self, indexable: impl Fn(&str) -> bool) -> Vec<ClassSummary> {
        // 按镜像偏移顺序访问、且不拷贝未压缩的资源。线程上限适用于单个镜像，
        // 使用外层已有的 Rayon 线程池，不再创建线程池。
        const MAX_CHUNKS: usize = 4;
        const MIN_CLASSES_PER_CHUNK: usize = 1024;
        let mut entries: Vec<_> = self
            .classes
            .iter()
            .filter(|(name, _)| indexable(name))
            .enumerate()
            .collect();
        entries.sort_unstable_by_key(|(_, (_, resource))| resource.offset);

        let summarize = |chunk: &[(usize, (&String, &Resource))]| {
            chunk
                .iter()
                .filter_map(|&(ordinal, (name, resource))| {
                    let bytes = self.resource_bytes(resource)?;
                    Some((ordinal, summarize_class(name, &bytes)?))
                })
                .collect::<Vec<_>>()
        };
        let chunk_size = entries
            .len()
            .div_ceil(MAX_CHUNKS)
            .max(MIN_CLASSES_PER_CHUNK);
        let mut summaries: Vec<_> =
            if rayon::current_num_threads() > 1 && chunk_size < entries.len() {
                entries.par_chunks(chunk_size).flat_map(summarize).collect()
            } else {
                summarize(&entries)
            };
        // 即使两个镜像条目的类文件头误用同一个类名，也维持原来的同名类优先级。
        summaries.sort_unstable_by(|(ia, a), (ib, b)| a.name.cmp(&b.name).then_with(|| ia.cmp(ib)));
        summaries.into_iter().map(|(_, summary)| summary).collect()
    }

    fn read_resource(&self, resource: &Resource) -> Option<Vec<u8>> {
        self.resource_bytes(resource).map(Cow::into_owned)
    }

    fn resource_bytes(&self, resource: &Resource) -> Option<Cow<'_, [u8]>> {
        let start = self
            .data_start
            .checked_add(usize::try_from(resource.offset).ok()?)?;
        if resource.compressed == 0 {
            let end = start.checked_add(usize::try_from(resource.uncompressed).ok()?)?;
            return self.mmap.get(start..end).map(Cow::Borrowed);
        }
        // 用 `jlink --compress` 生成的镜像才会压缩；标准 JDK 发行版不压缩。
        let end = start.checked_add(usize::try_from(resource.compressed).ok()?)?;
        let mut content = self.mmap.get(start..end)?.to_vec();
        // 压缩可以叠好几层，每层一个头：逐层解开，直到内容不再以压缩头开始
        while let Some(header) = self.compressed_header(&content) {
            let payload = content.get(COMPRESSED_HEADER_SIZE..)?;
            content = match self.string_bytes(header.decompressor)? {
                b"zip" => miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(
                    payload,
                    header.uncompressed,
                )
                .ok()?,
                b"compact-cp" => self.expand_shared_strings(payload)?,
                other => {
                    tracing::debug!("不支持的 jimage 解压器 {}", String::from_utf8_lossy(other));
                    return None;
                }
            };
        }
        Some(Cow::Owned(content))
    }

    fn compressed_header(&self, content: &[u8]) -> Option<CompressedHeader> {
        let header = content.get(..COMPRESSED_HEADER_SIZE)?;
        let u32_at = |pos: usize| {
            let b = [
                header[pos],
                header[pos + 1],
                header[pos + 2],
                header[pos + 3],
            ];
            if self.little_endian {
                u32::from_le_bytes(b)
            } else {
                u32::from_be_bytes(b)
            }
        };
        let u64_at = |pos: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&header[pos..pos + 8]);
            if self.little_endian {
                u64::from_le_bytes(b)
            } else {
                u64::from_be_bytes(b)
            }
        };
        if u32_at(0) != COMPRESSED_MAGIC {
            return None;
        }
        // 4..12 是压缩后大小，24..28 是配置偏移，28 是末层标记，解压都用不到
        Some(CompressedHeader {
            uncompressed: usize::try_from(u64_at(12)).ok()?,
            decompressor: u32_at(20),
        })
    }

    /// 字符串表里 `offset` 处以 NUL 结尾的字符串（原始的 modified UTF-8 字节）。
    fn string_bytes(&self, offset: u32) -> Option<&[u8]> {
        let strings = self.mmap.get(self.strings_start..self.data_start)?;
        let tail = strings.get(offset as usize..)?;
        let end = tail.iter().position(|b| *b == 0)?;
        Some(&tail[..end])
    }

    /// `compact-cp`：常量池里的 UTF8 常量被换成了字符串表的引用，还原成原来的 class 文件。
    /// 做法和 OpenJDK 的 `StringSharingDecompressor` 一致。
    fn expand_shared_strings(&self, input: &[u8]) -> Option<Vec<u8>> {
        const CONSTANT_UTF8: u8 = 1;
        const EXTERNALIZED_STRING: u8 = 23;
        const EXTERNALIZED_STRING_DESCRIPTOR: u8 = 25;

        let push_utf8 = |out: &mut Vec<u8>, bytes: &[u8]| -> Option<()> {
            out.push(CONSTANT_UTF8);
            out.extend_from_slice(&u16::try_from(bytes.len()).ok()?.to_be_bytes());
            out.extend_from_slice(bytes);
            Some(())
        };

        let mut reader = ByteReader {
            data: input,
            pos: 0,
        };
        let mut out = Vec::with_capacity(input.len() * 2);
        // magic、minor、major
        out.extend_from_slice(reader.take(8)?);
        let count = reader.u16()?;
        out.extend_from_slice(&count.to_be_bytes());
        let mut i = 1;
        while i < count {
            let tag = reader.u8()?;
            match tag {
                CONSTANT_UTF8 => {
                    let len = reader.u16()?;
                    out.push(tag);
                    out.extend_from_slice(&len.to_be_bytes());
                    out.extend_from_slice(reader.take(len as usize)?);
                }
                EXTERNALIZED_STRING => {
                    let index = reader.compressed_int()?;
                    push_utf8(&mut out, self.string_bytes(index)?)?;
                }
                EXTERNALIZED_STRING_DESCRIPTOR => {
                    let desc = self.reconstruct_descriptor(&mut reader)?;
                    push_utf8(&mut out, &desc)?;
                }
                _ => {
                    let size = match tag {
                        3 | 4 | 9 | 10 | 11 | 12 | 17 | 18 => 4,
                        5 | 6 => 8,
                        7 | 8 | 16 | 19 | 20 => 2,
                        15 => 3,
                        _ => return None,
                    };
                    out.push(tag);
                    out.extend_from_slice(reader.take(size)?);
                    // long / double 占两个常量池槽位
                    if matches!(tag, 5 | 6) {
                        i += 1;
                    }
                }
            }
            i += 1;
        }
        out.extend_from_slice(&input[reader.pos..]);
        Some(out)
    }

    /// 描述符模板里每个 `L` 后面补上“包名/”和简单类名，名字都是字符串表的引用。
    fn reconstruct_descriptor(&self, reader: &mut ByteReader<'_>) -> Option<Vec<u8>> {
        let template = self.string_bytes(reader.compressed_int()?)?;
        let flow_len = reader.compressed_int()? as usize;
        let mut flow = ByteReader {
            data: reader.take(flow_len)?,
            pos: 0,
        };
        let mut desc = Vec::with_capacity(template.len() * 2);
        for &b in template {
            desc.push(b);
            if b == b'L' {
                let package = self.string_bytes(flow.compressed_int()?)?;
                if !package.is_empty() {
                    desc.extend_from_slice(package);
                    desc.push(b'/');
                }
                desc.extend_from_slice(self.string_bytes(flow.compressed_int()?)?);
            }
        }
        Some(desc)
    }
}

struct CompressedHeader {
    uncompressed: usize,
    decompressor: u32,
}

struct ByteReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let bytes = self.data.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(bytes)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u16(&mut self) -> Option<u16> {
        let b = self.take(2)?;
        Some(u16::from_be_bytes([b[0], b[1]]))
    }

    /// OpenJDK `CompressIndexes` 的变长整数：首字节最高位为 1 时，第 5–6 位是总字节数、
    /// 低 5 位是数值的最高部分；否则固定 4 字节大端。
    fn compressed_int(&mut self) -> Option<u32> {
        let head = self.u8()?;
        let (len, mut value) = if head & 0x80 != 0 {
            ((head >> 5) & 0x3, u32::from(head & 0x1f))
        } else {
            (4, u32::from(head))
        };
        for _ in 1..len {
            value = (value << 8) | u32::from(self.u8()?);
        }
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn java_home() -> Option<PathBuf> {
        let home = PathBuf::from(std::env::var_os("JAVA_HOME")?);
        home.join("lib/modules").is_file().then_some(home)
    }

    #[test]
    fn class_summaries_match_serial_scan() {
        let class = crate::tests::simple_class_bytes("java/lang/Object");
        let mut payload = class.clone();
        let mut other = class.clone();
        let flags = other.len() - 14;
        other[flags + 1] |= 0x10;
        payload.extend_from_slice(&other);
        let compressed_offset = payload.len();
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&class, 6);
        let mut header = [0u8; COMPRESSED_HEADER_SIZE];
        header[..4].copy_from_slice(&COMPRESSED_MAGIC.to_le_bytes());
        header[4..12].copy_from_slice(&(compressed.len() as u64).to_le_bytes());
        header[12..20].copy_from_slice(&(class.len() as u64).to_le_bytes());
        header[28] = 1;
        payload.extend_from_slice(&header);
        payload.extend_from_slice(&compressed);
        let invalid_offset = payload.len();
        payload.extend_from_slice(&[0; 8]);

        let strings = b"zip\0";
        let mut mmap = memmap2::MmapMut::map_anon(strings.len() + payload.len()).unwrap();
        mmap[..strings.len()].copy_from_slice(strings);
        mmap[strings.len()..].copy_from_slice(&payload);
        let mut classes: FxHashMap<_, _> = (0..1536)
            .map(|i| {
                (
                    format!("fixture/Class{i}"),
                    Resource {
                        offset: (i % 2 * class.len()) as u64,
                        compressed: 0,
                        uncompressed: class.len() as u64,
                    },
                )
            })
            .collect();
        for (name, offset, compressed, uncompressed) in [
            (
                "fixture/Zipped",
                compressed_offset,
                header.len() + compressed.len(),
                class.len(),
            ),
            ("fixture/BadHeader", invalid_offset, 0, 8),
            ("fixture/OutOfBounds", invalid_offset, 0, 9),
            ("fixture/package-info", 0, 0, class.len()),
        ] {
            classes.insert(
                name.to_owned(),
                Resource {
                    offset: offset as u64,
                    uncompressed: uncompressed as u64,
                    compressed: compressed as u64,
                },
            );
        }
        let image = JImage {
            mmap: mmap.make_read_only().unwrap(),
            little_endian: true,
            strings_start: 0,
            data_start: strings.len(),
            classes,
            module_infos: Vec::new(),
        };
        let indexable = |name: &str| !name.ends_with("package-info");
        assert_eq!(image.read_class("fixture/Zipped"), Some(class));
        let mut reference: Vec<_> = image
            .class_names()
            .filter(|name| indexable(name))
            .filter_map(|name| summarize_class(name, &image.read_class(name)?))
            .collect();
        reference.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(reference.len(), 1537);
        assert!(reference
            .windows(2)
            .any(|pair| pair[0].access != pair[1].access));
        for threads in [1, 4] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            assert_eq!(pool.install(|| image.class_summaries(indexable)), reference);
        }
    }

    /// 用 `jlink --compress` 生成只含 `java.base` 的镜像：`zip`（2）和 `compact-cp`（1）
    /// 压缩后读出的每个类都应和不压缩（0）时逐字节相同。没有 `JAVA_HOME` 或 jlink 时跳过。
    #[test]
    fn compressed_jlink_images() {
        let Some(home) = java_home() else {
            return;
        };
        let jlink = home.join(format!("bin/jlink{}", std::env::consts::EXE_SUFFIX));
        if !jlink.is_file() {
            return;
        }
        let root = std::env::temp_dir().join(format!("ja-jimage-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let link = |compress: &str| {
            let out = root.join(format!("compress{compress}"));
            let status = std::process::Command::new(&jlink)
                .args([
                    "--add-modules",
                    "java.base",
                    "--compress",
                    compress,
                    "--output",
                ])
                .arg(&out)
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "jlink --compress {compress} 失败");
            JImage::open(&out.join("lib/modules")).unwrap()
        };
        let reference = link("0");
        let names: Vec<&str> = reference.class_names().collect();
        assert!(names.len() > 1000);
        for compress in ["2", "1"] {
            let image = link(compress);
            assert_eq!(image.class_names().count(), names.len());
            for name in &names {
                let bytes = image.read_class(name);
                assert!(bytes.is_some(), "--compress {compress}: 读不出 {name}");
                assert_eq!(
                    bytes,
                    reference.read_class(name),
                    "--compress {compress}: {name}"
                );
            }
            assert_eq!(image.module_infos(), reference.module_infos());
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
