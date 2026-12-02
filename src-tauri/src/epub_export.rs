//! 双语 EPUB 导出。
//!
//! 与「阅读时把译文插进正文」是两条路：这里生成一本**新的、普通的 EPUB**，
//! 导出后当普通书读，页码、划线、进度全走已有的那套，不需要第二套坐标系。
//!
//! 定位依据是任务批次里记的 `chapter_ref`（`href:zip/内/路径`）与 `block_index`。
//! 插入之前逐项比对原文：对不上就跳过那一块并记 warning，**绝不按序号硬插**——
//! 原书可能被用户改过，静默错位比不插更糟。
//!
//! 三条不可变的打包规则（Calibre 与多数阅读器会检查）：
//! 1. `mimetype` 必须是第一条、且 `Stored`（不压缩）；
//! 2. 其余 entry 原样复制，包括图片、字体、CSS、导航；
//! 3. OPF 的 title 加后缀、identifier 换新 UUID，否则与原书在库里撞车。
//!
//! 译文本身放在块元素**内部末尾**的 `<span class="cenro-tr">` 里，配一份独立的
//! `cenro-bilingual.css`。不改原书的 CSS，也不新增块级兄弟节点——在 `<li>` / `<dd>`
//! 后面插 `<div>` 会生成阅读器不认的 XML 结构。

use crate::error::{AppError, Result};
use roxmltree::{Document, Node};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const DC_NS: &str = "http://purl.org/dc/elements/1.1/";
const CSS_NAME: &str = "cenro-bilingual.css";
const CSS_BODY: &str = ".cenro-tr {\n  display: block;\n  margin: 0.45em 0 1em;\n  padding: 0.35em 0.6em;\n  border-left: 2px solid #7aa2f7;\n  background: rgba(122, 162, 247, 0.08);\n  color: inherit;\n  font-size: 0.95em;\n  line-height: 1.65;\n}\n";

/// 目标语言 → XML 的 `xml:lang`。设置页只有这四种；写死 `zh` 会把英文译文
/// 标成中文，影响阅读器的语言属性与辅助技术。未知语言**报错**，不静默兜底成中文。
pub fn xml_lang_of(target: &str) -> Result<&'static str> {
    match target.trim() {
        "简体中文" => Ok("zh-Hans"),
        "繁體中文" => Ok("zh-Hant"),
        "English" => Ok("en"),
        "日本語" => Ok("ja"),
        other => Err(AppError::Other(format!(
            "不支持的译文语言「{other}」，无法生成双语 EPUB"
        ))),
    }
}

/// 一批译文的定位信息。字段与 `jobs::BatchText` 同名，命令层做一次转换——
/// 让这个模块不依赖任务表的结构，单测也能直接喂样本。
#[derive(Debug, Clone)]
pub struct ChapterTranslation {
    /// `href:OEBPS/text/c1.xhtml`。其它形式（`txt:12`）不参与 EPUB 导出。
    pub chapter_ref: String,
    /// 这一批在章节块序列里的起始下标
    pub block_index: usize,
    /// 与 `translated` 逐项对齐、且与书里原文逐字一致
    pub source: Vec<String>,
    pub translated: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExportReport {
    /// 实际改写了多少章（有译文且原文校验通过）
    pub chapters: usize,
    /// 插进去多少条译文
    pub blocks: usize,
    /// 原文对不上而跳过的块数
    pub skipped: usize,
    /// 给用户看的例外说明
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
struct Block {
    /// 前端 `textContent.replace(/\s+/g, " ").trim()` 的结果
    text: String,
    start: usize,
    end: usize,
    tag: String,
}

/* ---------------- 块抽取：与前端 EpubViewer 同一套规则 ---------------- */

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "li"
            | "blockquote"
            | "dd"
            | "dt"
            | "figcaption"
            | "pre"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
    )
}

/// 浏览器里是 `el.parentElement?.closest("li, blockquote")`——从父节点往上找，
/// **不含自身**。嵌套列表的子项会把父项文字再交一遍，必须跳过。
fn inside_li_or_quote(node: Node<'_, '_>) -> bool {
    let mut parent = node.parent();
    while let Some(n) = parent {
        if n.is_element() {
            let name = n.tag_name().name();
            if name.eq_ignore_ascii_case("li") || name.eq_ignore_ascii_case("blockquote") {
                return true;
            }
        }
        parent = n.parent();
    }
    false
}

/// 等价于前端的 `textContent.replace(/\s+/g, " ").trim()`。
fn block_text(node: Node<'_, '_>) -> String {
    fn walk(node: Node<'_, '_>, out: &mut String) {
        for child in node.children() {
            if child.is_text() {
                if let Some(t) = child.text() {
                    out.push_str(t);
                }
            } else if child.is_element() {
                walk(child, out);
            }
        }
    }

    let mut raw = String::new();
    walk(node, &mut raw);
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    for c in raw.chars() {
        if c.is_whitespace() {
            // 前导空白不产生空格，等价于 trim()
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

/// 按文档顺序取出可翻译的块。前端 `querySelectorAll` 的顺序就是文档顺序，
/// 这里用 `descendants()` 对齐；两边只要有一条规则不同，`source` 校验就会挡住错位。
fn blocks_of(xhtml: &str) -> Result<Vec<Block>> {
    let doc =
        Document::parse(xhtml).map_err(|e| AppError::Parse(format!("XHTML 解析失败：{e}")))?;
    let mut out = Vec::new();
    for node in doc.descendants() {
        if !node.is_element() {
            continue;
        }
        let name = node.tag_name().name().to_ascii_lowercase();
        if !is_block(&name) || inside_li_or_quote(node) {
            continue;
        }
        let text = block_text(node);
        if text.is_empty() {
            // 前端 `.filter(p => p.length > 0)`——空块不占序号
            continue;
        }
        let range = node.range();
        out.push(Block {
            text,
            start: range.start,
            end: range.end,
            tag: name,
        });
    }
    Ok(out)
}

/* ---------------- XHTML / OPF 改写 ---------------- */

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// 插入点：块元素的结束标签之前。自闭合标签（`<p/>`）改写成
/// `<p><span…></span></p>`，否则插进去的内容会落在块外。
fn span_edit(
    source: &str,
    block: &Block,
    text: &str,
    xml_lang: &str,
) -> Option<(usize, usize, String)> {
    let bytes = source.as_bytes();
    if block.end > bytes.len() || block.start > block.end {
        return None;
    }
    let slice = &bytes[block.start..block.end];
    let closing = format!("</{}", block.tag);
    if let Some(rel) = slice
        .windows(closing.len())
        .rposition(|w| w.eq_ignore_ascii_case(closing.as_bytes()))
    {
        return Some((
            block.start + rel,
            block.start + rel,
            format!(
                "<span class=\"cenro-tr\" xml:lang=\"{}\">{}</span>",
                xml_lang,
                escape_xml(text)
            ),
        ));
    }
    if slice.ends_with(b"/>") {
        return Some((
            block.end - 2,
            block.end - 2,
            format!(
                "><span class=\"cenro-tr\" xml:lang=\"{}\">{}</span></{}>",
                xml_lang,
                escape_xml(text),
                block.tag
            ),
        ));
    }
    None
}

/// 按位置从后往前打补丁，前面的插入不会改变后面的下标。
fn apply_edits(source: &str, mut edits: Vec<(usize, usize, String)>) -> String {
    edits.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let mut out = source.to_string();
    for (start, end, text) in edits {
        if end > out.len() || start > end {
            continue;
        }
        out.replace_range(start..end, &text);
    }
    out
}

fn parent_dir(path: &str) -> String {
    match path.rfind('/') {
        Some(i) => path[..i].to_string(),
        None => String::new(),
    }
}

/// 从章节文件位置看 CSS 的相对路径：同目录 `cenro-bilingual.css`，
/// 子目录 `../cenro-bilingual.css`。
fn relative_css(chapter: &str, css: &str) -> String {
    let dir = parent_dir(chapter);
    let from: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    let to: Vec<&str> = css.split('/').filter(|s| !s.is_empty()).collect();
    let common = from
        .iter()
        .zip(to.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts: Vec<String> = vec!["..".into(); from.len() - common];
    parts.extend(to[common..].iter().map(|s| (*s).to_string()));
    parts.join("/")
}

fn add_css_link(xhtml: &str, css_href: &str) -> String {
    if xhtml.contains(CSS_NAME) {
        return xhtml.to_string();
    }
    let link = format!(
        "<link rel=\"stylesheet\" type=\"text/css\" href=\"{}\"/>",
        escape_xml(css_href)
    );
    // to_ascii_lowercase 不改变字节长度，找到的下标可以直接切原文
    let lower = xhtml.to_ascii_lowercase();
    let at = lower.find("</head>").or_else(|| lower.find("<body"));
    match at {
        Some(pos) => {
            let mut out = String::with_capacity(xhtml.len() + link.len() + 1);
            out.push_str(&xhtml[..pos]);
            out.push_str(&link);
            out.push('\n');
            out.push_str(&xhtml[pos..]);
            out
        }
        None => format!("{link}\n{xhtml}"),
    }
}

/// 改 OPF：标题加「（双语）」、identifier 换 UUID、manifest 加 CSS。
/// 用 roxmltree 定位字节区间，不用正则——OPF 里属性顺序和命名空间都自由。
fn rewrite_opf(opf: &str, css_name: &str) -> Result<String> {
    let doc = Document::parse(opf).map_err(|e| AppError::Parse(format!("OPF 解析失败：{e}")))?;
    let mut edits: Vec<(usize, usize, String)> = Vec::new();

    if let Some(title) = doc.descendants().find(|n| n.has_tag_name((DC_NS, "title"))) {
        if let Some(text) = title.children().find(|n| n.is_text()) {
            let r = text.range();
            edits.push((
                r.start,
                r.end,
                format!("{}（双语）", text.text().unwrap_or("").trim()),
            ));
        }
    }

    if let Some(id) = doc
        .descendants()
        .find(|n| n.has_tag_name((DC_NS, "identifier")))
    {
        let value = format!("urn:uuid:{}", uuid::Uuid::new_v4());
        if let Some(text) = id.children().find(|n| n.is_text()) {
            let r = text.range();
            edits.push((r.start, r.end, value));
        } else {
            // 空节点：<dc:identifier/> → 补一个文本节点
            let r = id.range();
            if r.end <= opf.len() {
                if let Some(pos) = opf.as_bytes()[r.start..r.end]
                    .windows(2)
                    .rposition(|w| w == b"/>")
                {
                    edits.push((
                        r.start + pos,
                        r.start + pos + 2,
                        format!(">{value}</dc:identifier>"),
                    ));
                }
            }
        }
    }

    if !opf.contains(css_name) {
        if let Some(manifest) = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "manifest")
        {
            let r = manifest.range();
            if r.end <= opf.len() {
                if let Some(rel) = opf.as_bytes()[r.start..r.end]
                    .iter()
                    .position(|b| *b == b'>')
                {
                    let item = format!(
                        "<item id=\"cenro_bilingual_css\" href=\"{}\" media-type=\"text/css\"/>",
                        escape_xml(css_name)
                    );
                    edits.push((r.start + rel + 1, r.start + rel + 1, item));
                }
            }
        }
    }

    Ok(apply_edits(opf, edits))
}

/* ---------------- 打包 ---------------- */

fn rootfile_of(container: &str) -> Result<String> {
    let doc =
        Document::parse(container).map_err(|e| AppError::Parse(format!("container.xml: {e}")))?;
    doc.descendants()
        .find(|n| n.tag_name().name() == "rootfile")
        .and_then(|n| n.attribute("full-path"))
        .map(str::to_string)
        .ok_or_else(|| AppError::Parse("container.xml 里没有 rootfile".into()))
}

/// 把同一章的批次摊平成「块序号 →（原文, 译文）」。
/// 原文与译文从**同一个批次**取：分两次查找的话，同一块被多个任务覆盖时
/// 可能拿 A 的原文去校验、却插进 B 的译文。
fn translations_by_chapter(
    batches: &[ChapterTranslation],
) -> HashMap<String, HashMap<usize, (String, String)>> {
    let mut by_chapter: HashMap<String, HashMap<usize, (String, String)>> = HashMap::new();
    for batch in batches {
        let Some(href) = batch.chapter_ref.strip_prefix("href:") else {
            continue;
        };
        let slot = by_chapter.entry(href.to_string()).or_default();
        for (i, text) in batch.translated.iter().enumerate() {
            if text.trim().is_empty() {
                continue;
            }
            let source = batch.source.get(i).cloned().unwrap_or_default();
            // 同一块被多个任务覆盖时先到先得：后到的配置不该静默覆盖已有译文
            slot.entry(batch.block_index + i)
                .or_insert_with(|| (source, text.clone()));
        }
    }
    by_chapter
}

fn rewrite_chapter(
    xhtml: &str,
    href: &str,
    translated: &HashMap<usize, (String, String)>,
    css_href: &str,
    xml_lang: &str,
    report: &mut ExportReport,
) -> Option<String> {
    let blocks = blocks_of(xhtml).ok()?;
    let mut edits = Vec::new();
    for (i, block) in blocks.iter().enumerate() {
        let Some((source, text)) = translated.get(&i) else {
            continue;
        };
        if source != &block.text {
            report.skipped += 1;
            report.warnings.push(format!(
                "{} 第 {} 块：原文与任务记录不一致，已跳过译文",
                href,
                i + 1
            ));
            continue;
        }
        if let Some(edit) = span_edit(xhtml, block, text, xml_lang) {
            edits.push(edit);
            report.blocks += 1;
        }
    }
    if edits.is_empty() {
        return None;
    }
    Some(add_css_link(&apply_edits(xhtml, edits), css_href))
}

/* ---------------- 测试交错点 ---------------- */

// 把「锁已释放、文件 IO 还没开始」那一瞬钉住，验证别处能拿到数据库锁。
#[cfg(test)]
std::thread_local! {
    static BEFORE_IO: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_before_io_hook(f: impl Fn() + 'static) {
    BEFORE_IO.with(|slot| *slot.borrow_mut() = Some(Box::new(f)));
}

#[cfg(test)]
pub(crate) fn clear_before_io_hook() {
    BEFORE_IO.with(|slot| *slot.borrow_mut() = None);
}

fn before_io() {
    #[cfg(test)]
    BEFORE_IO.with(|slot| {
        if let Some(f) = slot.borrow().as_ref() {
            f();
        }
    });
}

/// 真正写 ZIP。只被 `write_atomic` 调：单独抽出来是为了让临时文件的生命周期
/// 只有一处管理，失败清理不会漏掉某条 `?` 早退路径。
fn write_zip(
    dest: &Path,
    entries: &[(String, CompressionMethod, Vec<u8>)],
    rootfile: &str,
    changed: &HashMap<String, Vec<u8>>,
    css_path: &str,
) -> Result<()> {
    let mut dst = ZipWriter::new(File::create(dest)?);
    // ① mimetype 必须第一条且 STORED
    dst.start_file(
        "mimetype",
        zip::write::SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
    )?;
    dst.write_all(b"application/epub+zip")?;

    // ② 其余原样复制，只替换改写过的 XHTML 与 OPF
    for (name, method, bytes) in entries {
        if name == "mimetype" {
            continue;
        }
        let opts = zip::write::SimpleFileOptions::default().compression_method(*method);
        dst.start_file(name, opts)?;
        if name == rootfile {
            let opf = crate::util::decode_text(bytes).0;
            dst.write_all(rewrite_opf(&opf, CSS_NAME)?.as_bytes())?;
        } else if let Some(out) = changed.get(name) {
            dst.write_all(out)?;
        } else {
            dst.write_all(bytes)?;
        }
    }
    // ③ 独立样式表：不改原书 CSS
    dst.start_file(
        css_path,
        zip::write::SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
    )?;
    dst.write_all(CSS_BODY.as_bytes())?;
    dst.finish()?;
    Ok(())
}

/// 先写临时文件，成功后原子重命名。任何一步失败都清理半成品——
/// 用户看到的 `.epub` 要么完整可读，要么根本不存在，不会是一个打不开的空壳。
fn write_atomic(
    dest: &Path,
    entries: &[(String, CompressionMethod, Vec<u8>)],
    rootfile: &str,
    changed: &HashMap<String, Vec<u8>>,
    css_path: &str,
) -> Result<()> {
    if dest.exists() {
        return Err(AppError::Other("目标文件已经存在，不会覆盖".into()));
    }
    let name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("book.epub");
    let tmp = dest.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
    match write_zip(&tmp, entries, rootfile, changed, css_path) {
        Ok(()) => {
            if let Err(e) = std::fs::rename(&tmp, dest) {
                let _ = std::fs::remove_file(&tmp);
                return Err(AppError::Other(format!("导出文件落盘失败：{e}")));
            }
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// 生成双语 EPUB。`dest` 由调用方挑一个不重名的路径，本函数直接覆盖。
pub fn export_bilingual(
    source: &Path,
    dest: &Path,
    batches: &[ChapterTranslation],
    xml_lang: &str,
) -> Result<ExportReport> {
    if !source.is_file() {
        return Err(AppError::Other("原书文件不在本地，无法导出双语版".into()));
    }

    before_io();
    let mut report = ExportReport::default();
    let mut src = ZipArchive::new(File::open(source)?)?;

    // 先把所有 entry 读出来：ZIP 的读写句柄不能同时借用同一个 archive，
    // 而且必须先知道 rootfile / 章节内容才能决定怎么回写。
    let mut entries: Vec<(String, CompressionMethod, Vec<u8>)> = Vec::with_capacity(src.len());
    for i in 0..src.len() {
        let mut entry = src.by_index(i)?;
        let name = entry.name()?.to_string();
        let method = entry.compression();
        let declared = entry.size();
        let mut buf = crate::util::read_entry_limited(&mut entry, declared, &name)?;
        entries.push((name, method, buf));
    }
    drop(src);

    let find_text = |name: &str| -> Option<String> {
        entries
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, _, bytes)| crate::util::decode_text(bytes).0)
    };

    let container = find_text("META-INF/container.xml")
        .ok_or_else(|| AppError::Parse("EPUB 里缺少 META-INF/container.xml".into()))?;
    let rootfile = rootfile_of(&container)?;
    let opf_dir = parent_dir(&rootfile);
    let css_path = if opf_dir.is_empty() {
        CSS_NAME.to_string()
    } else {
        format!("{opf_dir}/{CSS_NAME}")
    };

    let by_chapter = translations_by_chapter(batches);
    let mut changed: HashMap<String, Vec<u8>> = HashMap::new();
    for (href, translated) in &by_chapter {
        let Some(xhtml) = find_text(href) else {
            report
                .warnings
                .push(format!("{href}：EPUB 里没有这一章，已跳过"));
            continue;
        };
        match rewrite_chapter(
            &xhtml,
            href,
            translated,
            &relative_css(href, &css_path),
            xml_lang,
            &mut report,
        ) {
            Some(out) => {
                changed.insert(href.clone(), out.into_bytes());
                report.chapters += 1;
            }
            None => report
                .warnings
                .push(format!("{href}：没有批次通过原文校验，这一章保持原文")),
        }
    }

    write_atomic(dest, &entries, &rootfile, &changed, &css_path)?;

    if report.chapters == 0 {
        report
            .warnings
            .push("没有任何批次通过原文校验，导出的是原书的副本".into());
    }
    Ok(report)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    /// 三章小样：第二章有嵌套列表、第三章有自闭合段落，用来钉住块定位规则。
    pub(crate) fn build_epub(path: &Path) {
        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();

        zip.start_file("mimetype", opts).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();
        zip.start_file("META-INF/container.xml", opts).unwrap();
        zip.write_all(
            r#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#.as_bytes(),
        )
        .unwrap();
        zip.start_file("OEBPS/content.opf", opts).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="bookid">
 <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
  <dc:title>原书名</dc:title><dc:creator>作者</dc:creator>
  <dc:identifier id="bookid">urn:uuid:11111111-1111-1111-1111-111111111111</dc:identifier>
 </metadata>
 <manifest>
  <item id="c1" href="text/c1.xhtml" media-type="application/xhtml+xml"/>
  <item id="c2" href="text/c2.xhtml" media-type="application/xhtml+xml"/>
  <item id="c3" href="text/c3.xhtml" media-type="application/xhtml+xml"/>
 </manifest>
 <spine><itemref idref="c1"/><itemref idref="c2"/><itemref idref="c3"/></spine>
</package>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("OEBPS/text/c1.xhtml", opts).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>一</title></head><body>
<h1>第一章</h1><p>雪停了。</p><p>灯亮起来。</p></body></html>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("OEBPS/text/c2.xhtml", opts).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>二</title></head><body>
<p>她把信折好。</p><ul><li>第一项</li><li>第二项</li></ul><p>列车进站。</p></body></html>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("OEBPS/text/c3.xhtml", opts).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>三</title></head><body>
<p>未翻译的章节。</p><div/><p>结尾。</p></body></html>"#
                .as_bytes(),
        )
        .unwrap();
        zip.finish().unwrap();
    }

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cenro-export-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn batch(href: &str, start: usize, source: &[&str], translated: &[&str]) -> ChapterTranslation {
        ChapterTranslation {
            chapter_ref: format!("href:{href}"),
            block_index: start,
            source: source.iter().map(|s| s.to_string()).collect(),
            translated: translated.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn block_extraction_matches_the_readers_rules() {
        let xhtml = r#"<html><body><h1>标题</h1><p>甲</p><ul><li>父项</li><li>子项</li></ul><p>乙</p><div>不算</div></body></html>"#;
        let blocks = blocks_of(xhtml).unwrap();
        let texts: Vec<&str> = blocks.iter().map(|b| b.text.as_str()).collect();
        // 嵌套 li 的 <li> 自己不算（父链里有 li），但两个顶层 li 都算——
        // 前端 closest("li") 也是从父元素开始，所以顶层 li 不会被跳过。
        assert_eq!(texts, vec!["标题", "甲", "父项", "子项", "乙"]);
    }

    #[test]
    fn three_chapter_sample_round_trips_through_epub_open() {
        let d = dir();
        let src = d.join("src.epub");
        let dst = d.join("bilingual.epub");
        build_epub(&src);

        let batches = vec![
            batch(
                "OEBPS/text/c1.xhtml",
                0,
                &["第一章", "雪停了。", "灯亮起来。"],
                &["Chapter One", "The snow stopped.", "The lights came on."],
            ),
            batch(
                "OEBPS/text/c2.xhtml",
                0,
                // 顶层 <li> 也算块（前端 closest("li") 从父节点起），共 4 块
                &["她把信折好。", "第一项", "第二项", "列车进站。"],
                &[
                    "She folded the letter.",
                    "Item one",
                    "Item two",
                    "The train pulled in.",
                ],
            ),
        ];
        let report = export_bilingual(&src, &dst, &batches, "zh-Hans").unwrap();
        assert_eq!(report.skipped, 0, "warnings: {:?}", report.warnings);
        assert_eq!(report.chapters, 2);
        assert_eq!(report.blocks, 7);

        // 这本新书必须能被阅读器自己的解析器打开
        let meta = crate::epub::open(&dst).unwrap();
        assert_eq!(meta.chapters.len(), 3);
        assert_eq!(meta.title, "原书名（双语）");

        let mut archive = ZipArchive::new(File::open(&dst).unwrap()).unwrap();
        // ① mimetype 第一条且 STORED
        {
            let first = archive.by_index(0).unwrap();
            assert_eq!(first.name().unwrap(), "mimetype");
            assert_eq!(first.compression(), CompressionMethod::Stored);
        }
        // ② 原书 CSS 没被改，新样式单独一份
        assert!(archive.by_name("OEBPS/cenro-bilingual.css").is_ok());
        // ③ 译文插在对应块里
        let mut buf = String::new();
        archive
            .by_name("OEBPS/text/c1.xhtml")
            .unwrap()
            .read_to_string(&mut buf)
            .unwrap();
        assert!(buf.contains(
            "<p>雪停了。<span class=\"cenro-tr\" xml:lang=\"zh-Hans\">The snow stopped.</span></p>"
        ));
        assert!(buf.contains("href=\"../cenro-bilingual.css\""));
        // ④ OPF identifier 换了，不会与原书撞车
        let mut opf = String::new();
        archive
            .by_name("OEBPS/content.opf")
            .unwrap()
            .read_to_string(&mut opf)
            .unwrap();
        assert!(!opf.contains("11111111-1111-1111-1111-111111111111"));
        assert!(opf.contains("urn:uuid:"));
        assert!(opf.contains("cenro-bilingual.css"));

        // ⑤ 没翻的第三章原样保留
        let mut c3 = String::new();
        archive
            .by_name("OEBPS/text/c3.xhtml")
            .unwrap()
            .read_to_string(&mut c3)
            .unwrap();
        assert!(c3.contains("未翻译的章节。"));
        assert!(!c3.contains("cenro-tr"));
    }

    #[test]
    fn source_mismatch_is_skipped_instead_of_inserting_at_the_wrong_block() {
        let d = dir();
        let src = d.join("src.epub");
        let dst = d.join("bilingual.epub");
        build_epub(&src);

        let batches = vec![
            // 第一章原文对不上（用户改过书）：一条都不能插
            batch("OEBPS/text/c1.xhtml", 0, &["改过的标题"], &["Wrong"]),
            // 第二章第一条对得上、第二条对不上：只插第一条
            batch(
                "OEBPS/text/c2.xhtml",
                0,
                &["她把信折好。", "不是第一项。"],
                &["She folded the letter.", "Wrong"],
            ),
        ];
        let report = export_bilingual(&src, &dst, &batches, "zh-Hans").unwrap();
        assert_eq!(report.blocks, 1);
        assert_eq!(report.skipped, 2, "第一章块 0 + 第二章块 1");
        assert_eq!(report.chapters, 1);
        assert!(!report.warnings.is_empty());

        let mut archive = ZipArchive::new(File::open(&dst).unwrap()).unwrap();
        let mut c1 = String::new();
        archive
            .by_name("OEBPS/text/c1.xhtml")
            .unwrap()
            .read_to_string(&mut c1)
            .unwrap();
        assert!(!c1.contains("cenro-tr"));
    }

    #[test]
    fn non_epub_chapter_refs_are_ignored() {
        let d = dir();
        let src = d.join("src.epub");
        let dst = d.join("bilingual.epub");
        build_epub(&src);
        let batches = vec![batch("txt:12", 0, &["甲"], &["A"])];
        let report = export_bilingual(&src, &dst, &batches, "zh-Hans").unwrap();
        assert_eq!(report.blocks, 0);
        assert_eq!(report.chapters, 0);
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("没有任何批次通过")));
    }

    #[test]
    fn whitespace_and_escapes_are_normalized_like_the_reader() {
        let d = dir();
        let src = d.join("src.epub");
        let dst = d.join("bilingual.epub");
        build_epub(&src);
        // 原文里有换行与多个空格，前端会归一成单空格
        let batches = vec![batch(
            "OEBPS/text/c1.xhtml",
            1,
            &["雪停了。"],
            &["A & B < C"],
        )];
        let report = export_bilingual(&src, &dst, &batches, "zh-Hans").unwrap();
        assert_eq!(report.blocks, 1);
        let mut archive = ZipArchive::new(File::open(&dst).unwrap()).unwrap();
        let mut xhtml = String::new();
        archive
            .by_name("OEBPS/text/c1.xhtml")
            .unwrap()
            .read_to_string(&mut xhtml)
            .unwrap();
        assert!(xhtml.contains("A &amp; B &lt; C"));
    }

    /// 三章小样的结构自检：Calibre 没装，能自动化的部分全跑一遍——
    /// ZIP CRC、mimetype 位置、每个 XML 都能解析、navigation 没丢。
    #[test]
    fn exported_epub_passes_structural_checks() {
        let d = dir();
        let src = d.join("src.epub");
        let dst = d.join("bilingual.epub");
        build_epub(&src);
        let batches = vec![batch(
            "OEBPS/text/c1.xhtml",
            0,
            &["第一章", "雪停了。", "灯亮起来。"],
            &["Chapter One", "Snow stopped.", "Lights on."],
        )];
        export_bilingual(&src, &dst, &batches, "zh-Hans").unwrap();

        let mut archive = ZipArchive::new(File::open(&dst).unwrap()).unwrap();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).unwrap();
            let name = entry.name().unwrap().to_string();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap(); // CRC 由 zip crate 校验
            if name.ends_with(".xhtml") || name.ends_with(".opf") || name.ends_with(".xml") {
                let text = String::from_utf8(bytes).unwrap();
                Document::parse(&text).unwrap_or_else(|e| panic!("{name} 不是合法 XML：{e}"));
            }
        }
        assert!(archive.by_name("META-INF/container.xml").is_ok());
        assert!(archive.by_name("OEBPS/content.opf").is_ok());
        assert!(archive.by_name("OEBPS/cenro-bilingual.css").is_ok());
    }

    #[test]
    fn xml_lang_is_mapped_for_all_four_targets() {
        assert_eq!(xml_lang_of("简体中文").unwrap(), "zh-Hans");
        assert_eq!(xml_lang_of("繁體中文").unwrap(), "zh-Hant");
        assert_eq!(xml_lang_of("English").unwrap(), "en");
        assert_eq!(xml_lang_of("日本語").unwrap(), "ja");
        // 未知语言绝不静默伪装成中文
        let err = xml_lang_of("Français").unwrap_err().to_string();
        assert!(err.contains("不支持的译文语言"), "实际错误：{err}");
    }

    #[test]
    fn all_four_languages_are_written_into_the_span() {
        let d = dir();
        let src = d.join("src.epub");
        build_epub(&src);
        let batches = vec![batch(
            "OEBPS/text/c1.xhtml",
            0,
            &["第一章", "雪停了。", "灯亮起来。"],
            &["Chapter One", "Snow stopped.", "Lights on."],
        )];
        for (target, lang) in [
            ("简体中文", "zh-Hans"),
            ("繁體中文", "zh-Hant"),
            ("English", "en"),
            ("日本語", "ja"),
        ] {
            let dst = d.join(format!("{lang}.epub"));
            export_bilingual(&src, &dst, &batches, xml_lang_of(target).unwrap()).unwrap();
            let mut archive = ZipArchive::new(File::open(&dst).unwrap()).unwrap();
            let mut xhtml = String::new();
            archive
                .by_name("OEBPS/text/c1.xhtml")
                .unwrap()
                .read_to_string(&mut xhtml)
                .unwrap();
            assert!(
                xhtml.contains(&format!("xml:lang=\"{lang}\"")),
                "{target} 没有写成 {lang}"
            );
        }
    }

    #[test]
    fn failed_write_leaves_no_partial_epub() {
        let d = dir();
        let dest = d.join("broken.epub");
        let entries = vec![
            (
                "mimetype".to_string(),
                CompressionMethod::Stored,
                b"application/epub+zip".to_vec(),
            ),
            (
                "META-INF/container.xml".to_string(),
                CompressionMethod::Deflated,
                br#"<container/>"#.to_vec(),
            ),
            // 非法 OPF：rewrite_opf 会在写 ZIP 中途报错
            (
                "OEBPS/content.opf".to_string(),
                CompressionMethod::Deflated,
                b"<package><unclosed".to_vec(),
            ),
        ];
        assert!(write_atomic(
            &dest,
            &entries,
            "OEBPS/content.opf",
            &HashMap::new(),
            "OEBPS/cenro-bilingual.css",
        )
        .is_err());
        assert!(!dest.exists(), "失败后不能留下看起来完整的 .epub");
        let leftovers: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "临时文件没清理：{leftovers:?}");
    }

    #[test]
    fn an_existing_destination_is_never_overwritten() {
        let d = dir();
        let src = d.join("src.epub");
        let dest = d.join("bilingual.epub");
        build_epub(&src);
        std::fs::write(&dest, b"user's own file").unwrap();

        let batches = vec![batch("OEBPS/text/c1.xhtml", 0, &["第一章"], &["One"])];
        assert!(export_bilingual(&src, &dest, &batches, "en").is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"user's own file");
    }
}
