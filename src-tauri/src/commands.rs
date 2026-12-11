use crate::cover;
use crate::db;
use crate::monet;
use crate::error::{AppError, Result};
use crate::models::{
    Anchor, Annotation, AnnotationKind, Book, BookStatus, LibraryRoot, Progress, ScanReport,
    SearchHit, TagCount,
};
use crate::scanner;
use crate::AppState;
use rusqlite::OptionalExtension;
use tauri::{AppHandle, Manager, State};

fn lock_conn<'a>(
    state: &'a AppState,
) -> Result<std::sync::MutexGuard<'a, rusqlite::Connection>> {
    state
        .db
        .lock()
        .map_err(|_| AppError::Other("数据库连接不可用".into()))
}

#[tauri::command]
pub fn list_roots(state: State<'_, AppState>) -> Result<Vec<LibraryRoot>> {
    let conn = lock_conn(&state)?;
    db::list_roots(&conn)
}

#[tauri::command]
pub fn add_root(state: State<'_, AppState>, path: String) -> Result<LibraryRoot> {
    let conn = lock_conn(&state)?;
    db::add_root(&conn, &path)
}

#[tauri::command]
pub fn remove_root(state: State<'_, AppState>, id: i64) -> Result<()> {
    let conn = lock_conn(&state)?;
    db::remove_root(&conn, id)
}

/// 莫奈取色：读一张背景图，返回主色相与饱和/明度。
///
/// 只取相不配色——派生色要按当前主题（亮/暗）各自算对比度，
/// 那是前端的事，见 `src/lib/monet.ts`。
///
/// 必须走阻塞线程池：一张 4K 图解码要两三百毫秒，同步命令会直接卡住 UI 线程，
/// 用户看到的是「勾了取色，界面僵一下」。
#[tauri::command]
pub async fn monet_palette(path: String) -> Result<monet::MonetSwatch> {
    tauri::async_runtime::spawn_blocking(move || monet::extract(&path))
        .await
        .map_err(|e| AppError::Other(format!("取色任务异常：{e}")))?
}

/// 扫描是重 IO 任务，放阻塞线程池，避免冻结 UI。
///
/// 数据库锁的作用域在 `scanner::scan` 内部：只包住「判读一本」与「写回一本」，
/// 遍历目录、生成封面都在锁外——扫一个几万文件的书库时，书架照样能翻。
#[tauri::command]
pub async fn scan_library(app: AppHandle) -> Result<ScanReport> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let report = scanner::scan(&state.db, &state.cover_dir)?;
        crate::logging::info(
            "scan",
            format!(
                "扫描完成：共 {} · 新增 {} · 更新 {} · 跳过 {} · 失败 {}",
                report.scanned, report.added, report.updated, report.skipped, report.failed
            ),
        );
        for f in report.failures.iter().take(20) {
            crate::logging::warn("scan", format!("{} → {}", f.path, f.message));
        }
        Ok::<_, AppError>(report)
    })
    .await
    .map_err(|e| {
        crate::logging::error("scan", format!("扫描任务崩溃：{e}"));
        AppError::Other(format!("扫描任务失败: {e}"))
    })?
}

#[tauri::command]
pub fn list_books(
    state: State<'_, AppState>,
    query: Option<String>,
    kind: Option<String>,
) -> Result<Vec<Book>> {
    let conn = lock_conn(&state)?;
    db::list_books(&conn, query.as_deref(), kind.as_deref())
}

#[tauri::command]
pub fn get_book(state: State<'_, AppState>, id: String) -> Result<Option<Book>> {
    // 锁定时按 id 直查也要返回「没有这本书」，不能返回 Some
    match visible_book(&state, &id) {
        Ok(book) => Ok(Some(book)),
        Err(_) => Ok(None),
    }
}

#[tauri::command]
pub fn save_progress(state: State<'_, AppState>, id: String, progress: Progress) -> Result<()> {
    visible_book(&state, &id)?;
    let conn = lock_conn(&state)?;
    db::save_progress(&conn, &id, &progress)
}

#[tauri::command]
pub fn library_stats(state: State<'_, AppState>) -> Result<i64> {
    let conn = lock_conn(&state)?;
    // 只报公开书架：把隐私书也算进去，「30 本」对上「27 本」就成了存在性侧信道
    db::count_visible(&conn)
}

// ---------------- TXT 阅读 ----------------

use crate::md;
use crate::mobi;
use crate::text::{self, TextBook};
use std::path::{Path, PathBuf};

/// 取一本书，并挡掉「锁定时按 id 直取隐私书」。
///
/// 关键是**返回和「查无此书」完全一样的错误**：如果这里回 403 / 「无权访问」，
/// 就等于告诉对方「这个 id 存在，只是不给你看」。id 是路径哈希，能算出来，
/// 所以这条守卫不是可选装饰。
fn visible_book(state: &AppState, id: &str) -> Result<Book> {
    let conn = lock_conn(state)?;
    let book = db::get_book(&conn, id)?
        .ok_or_else(|| AppError::Other("书籍不存在，请重新扫描书库".into()))?;
    if book.private && !state.unlocked() {
        return Err(AppError::Other("书籍不存在，请重新扫描书库".into()));
    }
    Ok(book)
}

fn book_path(state: &State<'_, AppState>, id: &str) -> Result<String> {
    Ok(visible_book(state, id)?.path)
}

/// 打开纯文字书（TXT / MOBI）：解码全文、切章，并把全文放进缓存。
#[tauri::command]
pub fn open_text_book(state: State<'_, AppState>, id: String) -> Result<TextBook> {
    let path = book_path(&state, &id)?;
    let (meta, full) = load_plain_text(&state, &id, Path::new(&path))?;
    let mut cache = state
        .text_cache
        .lock()
        .map_err(|_| AppError::Other("文本缓存不可用".into()))?;
    *cache = Some(crate::CachedText {
        book_id: id,
        text: full,
    });
    Ok(meta)
}

/// 按字节区间取正文。区间会被夹到字符边界，前端传任意值都不会 panic。
///
/// 实现放在 `read_text_range_inner`，好让「锁定后不能读缓存正文」能直接单测——
/// Tauri 的 `State` 包装没法在测试里构造，但 `AppState` 可以。
#[tauri::command]
pub fn read_text_range(
    state: State<'_, AppState>,
    id: String,
    start: usize,
    end: usize,
) -> Result<String> {
    read_text_range_inner(&state, &id, start, end)
}

fn read_text_range_inner(
    state: &AppState,
    id: &str,
    start: usize,
    end: usize,
) -> Result<String> {
    /*
     * 鉴权必须在任何缓存读取之前，且不能因为「命中缓存」就跳过。
     *
     * 原来只有缓存未命中时才走 `book_path()`（里面有 `visible_book`），
     * 于是隐私书锁上之后，只要正文还在 text_cache 里，就能继续一字一句读出来。
     * 自动过期没有回调，这里顺带把「因锁定而拒绝」的那条缓存清掉，
     * 不让明文一直留在内存里；公开书不受影响，不会每次都重新解码。
     */
    if let Err(e) = visible_book(state, id) {
        let cache_is_this_book = state
            .text_cache
            .lock()
            .map(|c| c.as_ref().map(|x| x.book_id == id).unwrap_or(false))
            .unwrap_or(false);
        if !state.unlocked() && cache_is_this_book {
            if let Ok(mut cache) = state.text_cache.lock() {
                *cache = None;
            }
        }
        return Err(e);
    }

    let cached = {
        let cache = state
            .text_cache
            .lock()
            .map_err(|_| AppError::Other("文本缓存不可用".into()))?;
        cache.as_ref().map(|c| c.book_id == id).unwrap_or(false)
    };

    // 缓存未命中（例如应用重启后直接进入阅读页）时补加载
    if !cached {
        let path = visible_book(state, id)?.path;
        let (_, full) = load_plain_text(state, id, Path::new(&path))?;
        let mut cache = state
            .text_cache
            .lock()
            .map_err(|_| AppError::Other("文本缓存不可用".into()))?;
        *cache = Some(crate::CachedText {
            book_id: id.to_string(),
            text: full,
        });
    }

    let cache = state
        .text_cache
        .lock()
        .map_err(|_| AppError::Other("文本缓存不可用".into()))?;
    let cached = cache
        .as_ref()
        .ok_or_else(|| AppError::Other("文本缓存为空".into()))?;

    let (s, e) = clamp_range(&cached.text, start, end);
    Ok(cached.text[s..e].to_string())
}

/// 按书籍格式选择解码器：TXT 走编码探测，MOBI 走 PDB/PalmDOC 解析。
/// 两者都产出「编码名 + 全文」，下游切章、区间读取、进度模型完全共用。
fn load_plain_text(
    state: &AppState,
    id: &str,
    path: &Path,
) -> Result<(TextBook, String)> {
    let format = {
        let conn = lock_conn(state)?;
        db::get_book(&conn, id)?
            .ok_or_else(|| AppError::Other("书籍不存在，请重新扫描书库".into()))?
            .format
    };

    if format == BookFormat::Markdown {
        let book = md::load(path)?;
        let meta = TextBook {
            encoding: book.encoding,
            total_bytes: book.text.len(),
            chapters: book.chapters,
        };
        return Ok((meta, book.text));
    }

    if format == BookFormat::Html {
        let bytes = std::fs::read(path)?;
        let (html, encoding) = crate::util::decode_text(&bytes);
        // 单文件 HTML 没有目录结构，按标题或固定字节兜底切章
        let text = mobi::html_to_text(&html);
        let meta = TextBook {
            encoding: encoding.to_string(),
            total_bytes: text.len(),
            chapters: text::split_chapters(&text),
        };
        return Ok((meta, text));
    }

    if format == BookFormat::Fb2 {
        let (meta, text) = crate::fb2::load(path)?;
        // FB2 自带书名与作者，与 MOBI 一样在首次打开时回写
        let (title, author) = crate::fb2::title_author(path);
        if title.is_some() || author.is_some() {
            if let Ok(conn) = lock_conn(state) {
                let _ = db::update_title_author(&conn, id, title.as_deref(), author.as_deref());
            }
        }
        return Ok((meta, text));
    }

    if format == BookFormat::Docx {
        return crate::docx::load(path);
    }

    if format == BookFormat::Rtf {
        return crate::rtf::load(path);
    }

    if format == BookFormat::Mhtml {
        return crate::mhtml::load(path);
    }

    if format.is_mobi_family() {
        let book = mobi::load(path)?;
        // MOBI 自带书名与作者，扫描阶段拿不到，这里回写进库
        if book.title.is_some() || book.author.is_some() {
            if let Ok(conn) = lock_conn(state) {
                let _ = db::update_title_author(
                    &conn,
                    id,
                    book.title.as_deref(),
                    book.author.as_deref(),
                );
            }
        }

        let meta = TextBook {
            encoding: book.encoding.to_string(),
            total_bytes: book.text.len(),
            chapters: text::split_chapters(&book.text),
        };
        return Ok((meta, book.text));
    }

    text::load(path)
}

fn clamp_range(text: &str, start: usize, end: usize) -> (usize, usize) {
    let len = text.len();
    let mut s = start.min(len);
    while s > 0 && !text.is_char_boundary(s) {
        s -= 1;
    }
    let mut e = end.min(len).max(s);
    while e < len && !text.is_char_boundary(e) {
        e += 1;
    }
    (s, e)
}

/// 返回书籍实际应该用哪种阅读器打开。
///
/// 扫描阶段的分类只是尽力而为：MOBI 既可能是文字书也可能是图片型漫画，
/// 而分类规则会随版本变化（新增漫画支持时就变了），老记录不会自动更新。
/// 打开前再判一次，顺手把数据库里的类型改对，书架下次就显示正确。
#[tauri::command]
pub fn book_kind(state: State<'_, AppState>, id: String) -> Result<String> {
    let book = visible_book(&state, &id)?;
    let conn = lock_conn(&state)?;

    if !book.format.is_mobi_family() {
        return Ok(book.book_type.as_str().to_string());
    }

    let probe = mobi::probe(Path::new(&book.path))?;
    let kind = if probe.image_count >= 3 {
        BookType::Comic
    } else {
        BookType::Novel
    };

    if kind != book.book_type {
        db::update_book_type(&conn, &id, kind)?;
    }
    Ok(kind.as_str().to_string())
}

// ---------------- 漫画 ----------------

use crate::comic;
use crate::models::{BookFormat, BookType};

fn comic_source(state: &State<'_, AppState>, id: &str) -> Result<(String, BookFormat)> {
    let book = visible_book(state, id)?;
    Ok((book.path, book.format))
}

/// 列出全部页面名（自然序）。前端据此做进度与预加载。
#[tauri::command]
pub fn list_comic_pages(state: State<'_, AppState>, id: String) -> Result<Vec<String>> {
    let (path, format) = comic_source(&state, &id)?;
    if format.is_mobi_family() {
        return mobi::list_images(Path::new(&path));
    }
    comic::list_pages(Path::new(&path), format, &state.comic_cache, &id)
}

/// 取某页可用的本地路径。CBZ / CBT 首次访问会解压到缓存，CB7 整包解压。
#[tauri::command]
pub fn comic_page_path(
    state: State<'_, AppState>,
    id: String,
    index: usize,
    name: String,
) -> Result<String> {
    let (path, format) = comic_source(&state, &id)?;

    // 图片型 MOBI / AZW3：按图片序号从记录里切出来落盘
    if format.is_mobi_family() {
        let resolved = mobi::extract_image(Path::new(&path), index, &state.comic_cache, &id)?;
        return Ok(resolved.to_string_lossy().into_owned());
    }

    let resolved = comic::page_path(
        Path::new(&path),
        format,
        index,
        &name,
        &state.comic_cache,
        &id,
    )?;
    Ok(resolved.to_string_lossy().into_owned())
}

// ---------------- 富文本（HTML / MD / DOCX / XLSX） ----------------

/// 文件 mtime（秒）。取不到时按 0：此时缓存只在同一本书内命中，
/// 文件真不在了，后面的读取会直接报错。
fn file_mtime(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 把一种富文本格式转成 HTML。章节只是这份 HTML 的字节区间，
/// 所以缓存 HTML 就等于缓存了全部章节的正文。
fn load_rich(format: BookFormat, path: &Path) -> Result<(String, String)> {
    match format {
        BookFormat::Html => {
            let bytes = std::fs::read(path)?;
            let (html, encoding) = crate::util::decode_text(&bytes);
            Ok((html, encoding.to_string()))
        }
        BookFormat::Markdown => {
            let bytes = std::fs::read(path)?;
            let (src, encoding) = crate::util::decode_text(&bytes);
            Ok((crate::md::to_html(&src), encoding.to_string()))
        }
        BookFormat::Docx => Ok((crate::docx::to_html(path)?, "utf-8".to_string())),
        BookFormat::Xlsx => Ok((crate::xlsx::to_html(path)?, "utf-8".to_string())),
        _ => Err(AppError::Other("这个格式不是富文本".into())),
    }
}

/// 取（或重建）这本书的富文本缓存。键是「书 + 文件 mtime」：
/// 文件被替换却没重新扫描时，mtime 变了就重新转换。
fn rich_html(state: &AppState, book: &Book) -> Result<std::sync::Arc<crate::CachedHtml>> {
    let mtime = file_mtime(Path::new(&book.path));
    let mut cache = state
        .html_cache
        .lock()
        .map_err(|_| AppError::Other("富文本缓存不可用".into()))?;
    let fresh = cache
        .as_ref()
        .map(|c| c.book_id == book.id && c.mtime == mtime)
        .unwrap_or(false);
    if !fresh {
        let (html, encoding) = load_rich(book.format, Path::new(&book.path))?;
        *cache = Some(std::sync::Arc::new(crate::CachedHtml {
            book_id: book.id.clone(),
            mtime,
            html,
            encoding,
        }));
    }
    cache
        .as_ref()
        .map(std::sync::Arc::clone)
        .ok_or_else(|| AppError::Other("富文本缓存为空".into()))
}

/// 删书 / 重新定位后丢掉这本书的缓存，避免继续用旧内容。
fn drop_html_cache(state: &AppState, id: &str) {
    if let Ok(mut cache) = state.html_cache.lock() {
        if cache
            .as_ref()
            .map(|c| c.book_id == id)
            .unwrap_or(false)
        {
            *cache = None;
        }
    }
}

/// 打开 HTML：按标题切章，返回章节区间。内容仍是原始 HTML，由前端清理后渲染。
#[tauri::command]
pub fn open_html_book(state: State<'_, AppState>, id: String) -> Result<TextBook> {
    let book = visible_book(&state, &id)?;
    let cache = rich_html(&state, &book)?;
    Ok(crate::html::book_from_html(&cache.html, &cache.encoding))
}

/// 取某一章的 HTML 片段。
#[tauri::command]
pub fn read_html_chapter(
    state: State<'_, AppState>,
    id: String,
    start: usize,
    end: usize,
) -> Result<String> {
    let book = visible_book(&state, &id)?;
    let cache = rich_html(&state, &book)?;
    Ok(crate::html::slice_html(&cache.html, start, end))
}

// ---------------- Markdown（富文本） ----------------

/// 打开 Markdown：转成 HTML 后按标题切章，前端复用 HTML 的渲染与清理。
#[tauri::command]
pub fn open_md_book(state: State<'_, AppState>, id: String) -> Result<TextBook> {
    let book = visible_book(&state, &id)?;
    let cache = rich_html(&state, &book)?;
    Ok(crate::md::book_from_html(&cache.html, &cache.encoding))
}

/// 取某一章的 HTML 片段。
#[tauri::command]
pub fn read_md_chapter(
    state: State<'_, AppState>,
    id: String,
    start: usize,
    end: usize,
) -> Result<String> {
    let book = visible_book(&state, &id)?;
    let cache = rich_html(&state, &book)?;
    Ok(crate::html::slice_html(&cache.html, start, end))
}

// ---------------- DOCX / XLSX（富文本） ----------------

/// Word：转 HTML 后按标题切章（无标题则整篇一章）。
#[tauri::command]
pub fn open_docx_book(state: State<'_, AppState>, id: String) -> Result<TextBook> {
    let book = visible_book(&state, &id)?;
    let cache = rich_html(&state, &book)?;
    Ok(crate::html::book_from_html(&cache.html, "utf-8"))
}

#[tauri::command]
pub fn read_docx_chapter(
    state: State<'_, AppState>,
    id: String,
    start: usize,
    end: usize,
) -> Result<String> {
    let book = visible_book(&state, &id)?;
    let cache = rich_html(&state, &book)?;
    Ok(crate::html::slice_html(&cache.html, start, end))
}

/// Excel：每张工作表一章，表格原样保留。
#[tauri::command]
pub fn open_xlsx_book(state: State<'_, AppState>, id: String) -> Result<TextBook> {
    let book = visible_book(&state, &id)?;
    let cache = rich_html(&state, &book)?;
    Ok(crate::html::book_from_html(&cache.html, "utf-8"))
}

#[tauri::command]
pub fn read_xlsx_chapter(
    state: State<'_, AppState>,
    id: String,
    start: usize,
    end: usize,
) -> Result<String> {
    let book = visible_book(&state, &id)?;
    let cache = rich_html(&state, &book)?;
    Ok(crate::html::slice_html(&cache.html, start, end))
}

// ---------------- OFD ----------------

/// 打开 OFD：只返回页数与首页尺寸，正文按需取。
#[tauri::command]
pub fn open_ofd(state: State<'_, AppState>, id: String) -> Result<crate::ofd::OfdMeta> {
    let path = book_path(&state, &id)?;
    crate::ofd::open(Path::new(&path))
}

/// 取某一页的 SVG。索引从 0 开始。
#[tauri::command]
pub fn ofd_page_svg(state: State<'_, AppState>, id: String, index: usize) -> Result<String> {
    let path = book_path(&state, &id)?;
    crate::ofd::page_svg(Path::new(&path), index)
}

// ---------------- EPUB ----------------

use crate::epub::{self, EpubMeta};

#[tauri::command]
pub fn open_epub(state: State<'_, AppState>, id: String) -> Result<EpubMeta> {
    let path = book_path(&state, &id)?;
    epub::open(Path::new(&path))
}

/// 取单章原始 XHTML，脚本与事件属性的清理在前端做（需要 DOM 语义）。
#[tauri::command]
pub fn read_epub_chapter(state: State<'_, AppState>, id: String, href: String) -> Result<String> {
    let path = book_path(&state, &id)?;
    epub::chapter(Path::new(&path), &href)
}

/// 章节内图片/字体等资源，按需解压到 epub_cache 并返回本地路径。
#[tauri::command]
pub fn read_epub_resource(
    state: State<'_, AppState>,
    id: String,
    href: String,
) -> Result<String> {
    let path = book_path(&state, &id)?;
    let resolved = epub::resource(Path::new(&path), &href, &state.epub_cache, &id)?;
    Ok(resolved.to_string_lossy().into_owned())
}

// ---------------- 编辑书籍信息 ----------------

/// 手动修改书名与作者。
///
/// 置位 meta_locked，之后扫描不会再用「从文件名推导的标题」覆盖它
/// —— 否则用户改一次名，下次文件变动（甚至只是重新扫描）就被改回去。
#[tauri::command]
pub fn update_book_meta(
    state: State<'_, AppState>,
    id: String,
    title: String,
    author: String,
) -> Result<()> {
    let title = title.trim();
    if title.is_empty() {
        return Err(AppError::Other("书名不能为空".into()));
    }

    let author = author.trim();
    let author = if author.is_empty() { None } else { Some(author) };

    visible_book(&state, &id)?;
    let conn = lock_conn(&state)?;
    db::set_meta(&conn, &id, title, author)
}

// ---------------- 移除 / 删除 ----------------

#[derive(serde::Serialize)]
pub struct RemoveReport {
    /// 文件是否已移入回收站
    pub file_trashed: bool,
    /// 文件已移走但记录没删掉，记录被置为「待恢复」（UX §10.2）
    pub pending: bool,
    /// 移除时顺带删掉了**应用自己复制进来的副本**（不是用户的原文件）。
    /// 前端据此不给「撤销」——文件都没了，恢复出来只会是一条「已丢失」的记录。
    pub removed_copy: bool,
    /// 这本书还有翻译任务正被 worker 使用，本次**什么都没动**（文件没进回收站、记录还在）。
    /// 非空时前端应提示「任务正在收尾」，等收到 `deleted` 事件后自动重试一次。
    pub cancelling_jobs: Vec<String>,
}

/// 从书架移除一本书。
///
/// - `delete_file = false`：只删记录、书库根与缓存。
///   用户自己的文件（扫描目录里的）保持不动，可撤销；
///   但**应用复制进来的副本**（`<data>/inbox`、`<data>/books`）会被一并清掉——
///   那是我们为了「双击就能读」造出来的文件，留着只会白占空间，而且再导入一次又是新的一份。
/// - `delete_file = true`：先把文件移入系统回收站，成功后才删记录
///
/// 顺序是有意的：文件移动失败时数据库保持原样，不会出现「记录没了文件还在」。
/// 反过来「文件已移走但删记录失败」概率极低，此时如实报错，并说明文件在回收站里。
/// 删书记录时一并清掉附属数据。
///
/// `ocr_pages` / `ocr_jobs` 没有书籍外键，光删 books 会把 OCR 出的全文留在库里：
/// 既是隐私残留，重新导入同一路径时又会混进新书。放在一个事务里，
/// 免得删了书却留着 OCR、或者反过来。
fn purge_book_record(conn: &rusqlite::Connection, id: &str) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    crate::ocr::clear_book(&tx, id)?;
    db::delete_book(&tx, id)?;
    tx.commit()?;
    Ok(())
}

#[tauri::command]
pub fn remove_book(
    state: State<'_, AppState>,
    id: String,
    delete_file: bool,
) -> Result<RemoveReport> {
    /*
     * 翻译任务的闸门，放在**动文件之前**。
     *
     * 顺序很重要：如果先移文件、再发现任务删不掉，用户会得到「文件进回收站了、
     * 这本书还在书架上、翻译还在跑」——比直接说「稍后再试」糟得多。
     *
     * 整个函数期间持有生命周期锁（含下面的移文件）。这本是低频操作、耗时几十到几百毫秒，
     * 换的是「检查与删除之间没人能抢任务」这个确定性。锁里没有网络，也不做长循环。
     */
    let leases = state.jobs.lifecycle.lock();
    {
        let conn = lock_conn(&state)?;
        /*
         * 必须看「所有活跃任务」，不能只看持租约的：
         * create 与删书并发时，如果 create 先赢，新任务还是 queued、没有租约。
         * 只看租约就会漏掉它，DELETE books 的外键级联把刚建的任务一起卷走——
         * 用户看到的是「提交了翻译，什么也没发生」。
         *
         * 没有租约的任务当场删掉（没有 worker 在写，不需要等事件）；
         * 只有持租约的置墓碑、等 worker 在批次边界自删并发出 deleted。
         */
        let active = crate::jobs::active_jobs_of_book(&conn, &id)?;
        if !active.is_empty() {
            for job in &active {
                if leases.contains_key(job) {
                    crate::jobs::mark_deleting(&conn, std::slice::from_ref(job))?;
                    if let Some(control) = state.jobs.control_of(job) {
                        control.request_cancel();
                    }
                } else {
                    // 没有 worker 在用，当场删；但仍返回 cancelling 让前端重试一次，
                    // 避免「create 刚赢、闸门这次就把新任务连同书一起删掉」。
                    conn.execute("DELETE FROM translation_jobs WHERE id = ?1", [job])?;
                }
            }
            state.jobs.notify();
            return Ok(RemoveReport {
                file_trashed: false,
                pending: false,
                removed_copy: false,
                cancelling_jobs: active,
            });
        }
    }

    let book = visible_book(&state, &id)?;
    let path = Path::new(&book.path);
    let mut removed_copy = false;

    if delete_file {
        if !path.exists() {
            return Err(AppError::Other("文件已不在原位置".into()));
        }
        delete_local_file(path)?;
    } else if managed_copy(&state.data_dir, path) && path.exists() {
        /*
         * 副本不进回收站：它不是用户的文件，用户也不会去回收站找它。
         * 删失败也不阻断移除——记录先干净，比留个删不掉的副本重要。
         */
        match std::fs::remove_file(path) {
            Ok(()) => {
                removed_copy = true;
                crate::logging::info("book", "移除时已清理库内副本");
            }
            Err(e) => crate::logging::warn("book", format!("清理副本失败：{e}")),
        }
    }

    // 文件可能已经进回收站：缓存里的正文不再可信
    drop_html_cache(&state, &id);

    let deleted = {
        let conn = lock_conn(&state)?;
        purge_book_record(&conn, &id)
    };

    if let Err(e) = deleted {
        // 删除事务只完成了前半段：文件进了回收站，记录没删掉。
        // 这里不假装能撤销（trash crate 没有跨平台恢复接口），直接置为
        // 「待恢复」，把决定权交回用户：重新定位，或移除记录（UX §10.2）。
        if delete_file {
            if let Ok(conn) = state.db.lock() {
                let _ = db::set_status(&conn, &id, BookStatus::Pending);
            }
            return Ok(RemoveReport {
                file_trashed: true,
                pending: true,
                removed_copy: false,
                cancelling_jobs: Vec::new(),
            });
        }
        return Err(e);
    }

    // 缓存清理失败不影响正确性，后台静默处理
    let _ = std::fs::remove_dir_all(state.comic_cache.join(&id));
    let _ = std::fs::remove_dir_all(state.epub_cache.join(&id));
    let _ = std::fs::remove_file(state.cover_dir.join(format!("{id}.jpg")));

    Ok(RemoveReport {
        file_trashed: delete_file,
        pending: false,
        removed_copy,
        cancelling_jobs: Vec::new(),
    })
}

/// 这本书的文件是不是**应用自己复制进来的副本**。
///
/// 判别就是看它在不在数据目录下面：`inbox/`（桌面双击打开）、
/// `books/`（移动端导入）都在里面，而扫描目录里的书是用户的原文件，在别处。
///
/// `manual/` 要排除：随包说明的文件被删掉后，下次启动会重新写一份内容
/// 却不会重建记录，反而在磁盘上留个孤儿。
fn managed_copy(data_dir: &Path, path: &Path) -> bool {
    path.starts_with(data_dir) && !path.starts_with(data_dir.join("manual"))
}

/// 「重新定位」一本书：把记录指到用户新选的文件。
///
/// 两种场景共用一条路径：文件被外部移走后找回（`missing`），以及删除事务
/// 中断后的待恢复记录（`status = pending`）。都只修路径，阅读进度与
/// 加入时间原样保留 —— 用户要的是「找到它」，不是「重新入库」。
#[tauri::command]
pub fn relocate_book(state: State<'_, AppState>, id: String, path: String) -> Result<Book> {
    let target = PathBuf::from(&path);
    if !target.exists() {
        return Err(AppError::Other("这个文件不存在或无法访问".into()));
    }

    let (book_type, format) = scanner::classify(&target)
        .ok_or_else(|| AppError::Other("这个格式不在支持范围内".into()))?;

    let meta = std::fs::metadata(&target)?;
    let size = meta.len() as i64;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let book = visible_book(&state, &id)?;
    let conn = lock_conn(&state)?;

    // 新路径已被另一条记录占用：硬指过去会撞 UNIQUE 约束，
    // 与其抛数据库错误，不如给一句能看懂的话。
    if let Some((other_id, _, _)) = db::existing_stamp(&conn, &path)? {
        if other_id != id {
            return Err(AppError::Other("这个文件已经在书架里了".into()));
        }
    }

    // 书名锁定过就尊重用户，否则跟着新文件名走——重新定位时选的
    // 往往正是改名后的那个文件，沿用旧名会让人以为没生效。
    let title = if book.meta_locked {
        None
    } else {
        Some(scanner::derive_title(&target, format))
    };

    db::relocate(
        &conn,
        &id,
        &path,
        size,
        mtime,
        title.as_deref(),
        book_type,
        format,
    )?;
    drop_html_cache(&state, &id);

    db::get_book(&conn, &id)?
        .ok_or_else(|| AppError::Other("重新定位后记录消失，请重新扫描书库".into()))
}

/// 删除本地文件。
///
/// 桌面走系统回收站，可手动恢复；移动端没有回收站概念，直接删除
/// （前端确认框的文案会随平台变化，不会假装能恢复）。
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn delete_local_file(path: &Path) -> Result<()> {
    trash::delete(path).map_err(|e| AppError::Other(format!("无法移入回收站：{e}")))
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn delete_local_file(path: &Path) -> Result<()> {
    let result = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    result.map_err(|e| AppError::Other(format!("删除失败：{e}")))
}

// ---------------- 封面重建 ----------------

#[derive(serde::Serialize)]
pub struct CoverReport {
    /// 真实产出了封面的书数
    pub rebuilt: usize,
    /// 无法读取源文件的书数
    pub failed: usize,
    /// 本来就没有封面的书数（TXT / PDF / 纯文字 MOBI）
    pub placeholder: usize,
}

/// 重新提取全部封面缩略图。
///
/// 为什么需要独立命令：封面只在扫描的「新增 / 文件已变化」分支里生成，
/// 清空 covers 目录后再扫描会走 `Ingest::Skipped` 提前返回，封面永远补不回来。
/// 这里直接遍历书籍重算，并回写 cover_path / cover_state。
///
/// 和扫描一样是重 IO（每本都要解包 + 解码），所以走阻塞线程池；
/// 数据库锁只在「读书目」与「批量写回」两端各出现一次。
#[tauri::command]
pub async fn rebuild_covers(app: AppHandle) -> Result<CoverReport> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        rebuild_all(&state.db, &state.cover_dir)
    })
    .await
    .map_err(|e| AppError::Other(format!("重建封面的任务失败: {e}")))?
}

/// 重建核心逻辑（与 Tauri 无关，便于单测）。
///
/// 分三段：锁内读书目 → **锁外逐本生成** → 锁内一个事务批量写回。
/// 中间那段是最贵的（解包 + 解码），原来整段都在锁里，重建封面期间
/// 书架、进度、标注全部排队。
pub fn rebuild_all(
    db: &std::sync::Arc<std::sync::Mutex<rusqlite::Connection>>,
    cover_dir: &Path,
) -> Result<CoverReport> {
    use crate::models::CoverState;

    // 与「扫描书库」互斥：两边都会写 covers/ 下同一批 jpg
    let _maintenance = scanner::maintenance_lock();

    let books = {
        let conn = db
            .lock()
            .map_err(|_| AppError::Other("数据库连接不可用".into()))?;
        db::list_books(&conn, None, None)?
    };

    let mut report = CoverReport {
        rebuilt: 0,
        failed: 0,
        placeholder: 0,
    };
    let mut done = Vec::with_capacity(books.len());

    for mut book in books {
        // 先删旧文件，否则 cover::build 的「已存在就直接返回」会命中空壳
        let stale = cover_dir.join(format!("{}.jpg", book.id));
        let _ = std::fs::remove_file(stale);

        let outcome = cover::generate(&book.id, book.format, Path::new(&book.path), cover_dir);

        match outcome.state {
            CoverState::Ready => report.rebuilt += 1,
            CoverState::Failed => report.failed += 1,
            _ => report.placeholder += 1,
        }

        book.cover_path = outcome.path;
        book.cover_state = outcome.state;
        done.push(book);
    }

    // 写回合成一个事务：几百条 upsert 各自提交会白等几百次 fsync
    {
        let mut conn = db
            .lock()
            .map_err(|_| AppError::Other("数据库连接不可用".into()))?;
        let tx = conn.transaction()?;
        for book in &done {
            db::upsert_book(&tx, book)?;
        }
        tx.commit()?;
    }

    Ok(report)
}

// ---------------- 缓存 ----------------

use crate::cache;

#[derive(serde::Serialize)]
pub struct CacheReport {
    pub comic: u64,
    pub epub: u64,
    pub covers: u64,
    /// 译文缓存条数。与上面三项不是同一种单位（条；那三个是字节），
    /// 但用户需要知道它有多大、能不能清。
    pub translation_rows: i64,
}

#[tauri::command]
pub fn cache_report(state: State<'_, AppState>) -> Result<CacheReport> {
    let translation_rows = {
        let conn = lock_conn(&state)?;
        conn.query_row("SELECT COUNT(*) FROM translation_cache", [], |r| r.get(0))?
    };
    Ok(CacheReport {
        comic: cache::dir_size(&state.comic_cache),
        epub: cache::dir_size(&state.epub_cache),
        covers: cache::dir_size(&state.cover_dir),
        translation_rows,
    })
}

/// kind: comic | epub | covers | translation | all（all 不含封面与译文缓存）
///
/// 译文缓存单独一个 kind：它是「翻译加速层」，不是解压缓存；
/// 混进 `all` 会让用户点“清理解压缓存”时连带丢掉几个月积累的译文。
#[tauri::command]
pub fn clear_cache(state: State<'_, AppState>, kind: String) -> Result<u64> {
    if kind == "translation" {
        let conn = lock_conn(&state)?;
        return Ok(conn.execute("DELETE FROM translation_cache", [])? as u64);
    }
    let mut freed = 0u64;
    match kind.as_str() {
        "comic" => freed += cache::clear_dir(&state.comic_cache)?,
        "epub" => freed += cache::clear_dir(&state.epub_cache)?,
        "covers" => freed += cache::clear_dir(&state.cover_dir)?,
        _ => {
            freed += cache::clear_dir(&state.comic_cache)?;
            freed += cache::clear_dir(&state.epub_cache)?;
        }
    }
    Ok(freed)
}

// ---------------- 备份 / 恢复 ----------------

use crate::backup::{
    self, BackupConfig, BackupScope, ExportReport, LocalBackup, RemoteBackup, RestoreReport,
    WebdavConfig,
};

/// 版本号写进备份包的 manifest，方便排查「这个包是哪版生成的」
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[tauri::command]
pub fn backup_config(state: State<'_, AppState>) -> Result<BackupConfig> {
    Ok(backup::load_config(&state.data_dir))
}

#[tauri::command]
pub fn save_backup_config(state: State<'_, AppState>, config: BackupConfig) -> Result<()> {
    // 旧明文还没迁走时拒绝写入，否则会用一份不含密码的配置覆盖掉原文件
    if backup::load_config(&state.data_dir).legacy_migration_failed {
        return Err(AppError::Other(
            "WebDAV 密码迁移未完成，配置暂不保存".into(),
        ));
    }
    backup::save_config(&state.data_dir, &config)
}

/// 生成备份包。`target` 为空时落到应用数据目录下的 backups/（移动端没有另存为对话框）。
///
/// 备份是重 IO（整库快照 + 压缩），放阻塞线程池，别让设置页卡住。
#[tauri::command]
pub async fn backup_export(
    app: AppHandle,
    target: Option<String>,
    include_covers: bool,
    include_private: bool,
) -> Result<ExportReport> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let path = match target.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
            Some(t) => std::path::PathBuf::from(t),
            None => state.backup_dir.join(backup::backup_file_name()),
        };

        let report = export_backup_with_db(
            &state.db,
            &state.cover_dir,
            &path,
            include_covers,
            include_private,
        )
        .map_err(|e| {
            crate::logging::failure("backup", "导出失败", &e);
            e
        })?;
        crate::logging::info(
            "backup",
            format!(
                "导出完成：{} 本 · 封面 {} · 含隐私 {} · {} KB",
                report.books,
                if include_covers { "是" } else { "否" },
                if include_private { "是" } else { "否" },
                report.bytes / 1024
            ),
        );

        // 记一笔「上次本地备份」。写失败只影响摘要文案，不影响备份本身。
        let mut config = backup::load_config(&state.data_dir);
        config.last_local_at = Some(report.created_at);
        config.include_covers = include_covers;
        let _ = backup::save_config(&state.data_dir, &config);

        Ok(report)
    })
    .await
    .map_err(|e| AppError::Other(format!("备份任务失败: {e}")))?
}

/// 本地导出：锁内只取一份 SQLite 快照（毫秒级），读封面、打 ZIP 全在锁外。
///
/// 与 WebDAV 上传同一套拆法。原来整趟导出——拷库、逐个 `fs::read` 封面、
/// 压缩——都攥着那把唯一的连接锁，备份期间书架、进度、标注全部排队。
fn export_backup_with_db(
    db: &std::sync::Arc<std::sync::Mutex<rusqlite::Connection>>,
    cover_dir: &Path,
    target: &Path,
    include_covers: bool,
    include_private: bool,
) -> Result<ExportReport> {
    let snapshot = {
        let conn = db
            .lock()
            .map_err(|_| AppError::Other("数据库连接不可用".into()))?;
        backup::snapshot_to_temp(&conn)?
    };

    let report = backup::export_from_snapshot(
        &snapshot,
        cover_dir,
        target,
        include_covers,
        include_private,
        APP_VERSION,
    );
    let _ = std::fs::remove_file(&snapshot);
    report
}

/// 备份前先问一次范围：有隐私书时前端要弹「是否一并备份」。
#[tauri::command]
pub fn backup_scope(state: State<'_, AppState>) -> Result<BackupScope> {
    let conn = lock_conn(&state)?;
    backup::scope(&conn)
}

#[tauri::command]
pub fn backup_list_local(state: State<'_, AppState>) -> Result<Vec<LocalBackup>> {
    Ok(backup::list_local(&state.backup_dir))
}

/// 删除应用自己产出的备份包。
///
/// 路径来自前端，所以必须先落回备份目录里再删——这条命令不能变成
/// 「凭一个字符串删任意文件」的后门。
#[tauri::command]
pub fn backup_delete_local(state: State<'_, AppState>, path: String) -> Result<()> {
    let target = Path::new(&path)
        .canonicalize()
        .map_err(|_| AppError::Other("备份包不存在".into()))?;
    let dir = state
        .backup_dir
        .canonicalize()
        .unwrap_or_else(|_| state.backup_dir.clone());

    if !target.starts_with(&dir) {
        return Err(AppError::Other("只能删除应用备份目录里的文件".into()));
    }
    std::fs::remove_file(&target)?;
    Ok(())
}

/*
 * 恢复备份是维护操作，必须夹住 worker 的生命周期。
 *
 * worker 在网络请求期间不持数据库锁，却持着租约——如果这时候恢复把库换了，
 * 它带着旧任务的结果回来，会往新库里写。所以恢复全程持有 lifecycle 锁：
 * 锁序永远是 lifecycle → db，与 worker 的 tick 一致；新任务抢不到，
 * 已有租约则直接拒绝恢复，让用户先取消。
 */
#[derive(Debug)]
struct RestoreGuard<'a> {
    _leases: std::sync::MutexGuard<'a, std::collections::HashMap<String, std::time::Instant>>,
}

fn restore_runtime_begin(runtime: &crate::jobs::JobRuntime) -> Result<RestoreGuard<'_>> {
    let leases = runtime.lifecycle.lock();
    if !leases.is_empty() {
        return Err(AppError::Other(
            "还有翻译任务正在运行，等它结束或先取消，再恢复备份".into(),
        ));
    }
    Ok(RestoreGuard { _leases: leases })
}

/// 恢复完成后的收尾：清掉旧会话的控制块，把备份里 running 的任务重新排队，
/// 再叫醒 worker。不做这一步的话，任务面板会一直显示「翻译中」却没人处理。
fn restore_runtime_finish(
    conn: &rusqlite::Connection,
    runtime: &crate::jobs::JobRuntime,
) -> Result<()> {
    runtime.clear_controls();
    crate::jobs::recover_after_restart(conn)?;
    runtime.notify();
    Ok(())
}

/// 用备份覆盖当前书库。书籍文件本身不动，只还原书架记录、进度与封面。
#[tauri::command]
pub async fn backup_restore(app: AppHandle, path: String) -> Result<RestoreReport> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        // 先拿生命周期锁（lifecycle → db），期间 worker 不能领新任务
        let guard = restore_runtime_begin(&state.jobs)?;
        let mut conn = state
            .db
            .lock()
            .map_err(|_| AppError::Other("数据库连接不可用".into()))?;
        let report = backup::restore(&mut conn, &state.cover_dir, std::path::Path::new(&path))
            .map_err(|e| {
                crate::logging::failure("backup", "恢复失败", &e);
                e
            })?;
        restore_runtime_finish(&conn, &state.jobs)?;
        drop(conn);
        drop(guard);
        crate::logging::info(
            "backup",
            format!("恢复完成：{} 本 · 封面 {}", report.books, report.covers),
        );

        // 书可能是另一台机器上的，缓存的全文 / 图片路径都可能失效
        if let Ok(mut cache) = state.text_cache.lock() {
            *cache = None;
        }
        Ok(report)
    })
    .await
    .map_err(|e| AppError::Other(format!("恢复任务失败: {e}")))?
}

/// WebDAV 密码不在前端手里：读配置时是空串，命令要发请求时从这里补。
///
/// 前端只在「用户刚输入了新密码」时带上非空值，其余一律空串。
fn resolve_webdav(state: &AppState, mut config: WebdavConfig) -> WebdavConfig {
    if config.password.trim().is_empty() {
        config.password =
            crate::secrets::get_named(&state.data_dir, backup::WEBDAV_SECRET).unwrap_or_default();
    }
    config.has_password = !config.password.is_empty();
    config
}

/// 清掉已保存的 WebDAV 密码（换匿名访问或彻底不备份时用）。
#[tauri::command]
pub fn clear_webdav_password(state: State<'_, AppState>) -> Result<()> {
    crate::secrets::clear_named(&state.data_dir, backup::WEBDAV_SECRET)
}

#[tauri::command]
pub async fn webdav_test(app: AppHandle, config: WebdavConfig) -> Result<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        backup::webdav_test(&resolve_webdav(&state, config))
    })
    .await
    .map_err(|e| AppError::Other(format!("测试连接失败: {e}")))?
}

#[tauri::command]
pub async fn webdav_upload(
    app: AppHandle,
    config: WebdavConfig,
    include_covers: bool,
    include_private: bool,
) -> Result<ExportReport> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let config = resolve_webdav(&state, config);

        /*
         * 锁只包住「拷一份快照」这一下（SQLite 在线备份，毫秒级）。
         *
         * 原来整个上传——建远程目录、打 ZIP、fs::read 整个包、PUT——都在这把锁里，
         * 备份期间书架、进度保存、标注全在排队，UI 看起来就是死了。
         * 现在锁在同一条语句里就还回去了，后面全是文件与网络。
         */
        let snapshot = {
            let conn = state
                .db
                .lock()
                .map_err(|_| AppError::Other("数据库连接不可用".into()))?;
            backup::snapshot_to_temp(&conn)?
        };

        let report = backup::webdav_upload(
            &snapshot,
            &state.cover_dir,
            &config,
            include_covers,
            include_private,
            APP_VERSION,
        );
        let _ = std::fs::remove_file(&snapshot);
        let report = report?;

        // 顺手把地址与账号存下来：下次打开设置不用重填
        let mut saved = backup::load_config(&state.data_dir);
        saved.webdav = config;
        saved.include_covers = include_covers;
        saved.last_webdav_at = Some(report.created_at);
        let _ = backup::save_config(&state.data_dir, &saved);

        Ok(report)
    })
    .await
    .map_err(|e| AppError::Other(format!("上传任务失败: {e}")))?
}

#[tauri::command]
pub async fn webdav_list(app: AppHandle, config: WebdavConfig) -> Result<Vec<RemoteBackup>> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        backup::webdav_list(&resolve_webdav(&state, config))
    })
    .await
    .map_err(|e| AppError::Other(format!("读取远端列表失败: {e}")))?
}

#[tauri::command]
pub async fn webdav_delete(app: AppHandle, config: WebdavConfig, name: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        backup::webdav_delete(&resolve_webdav(&state, config), &name)
    })
    .await
    .map_err(|e| AppError::Other(format!("删除失败: {e}")))?
}

#[tauri::command]
pub async fn webdav_restore(
    app: AppHandle,
    config: WebdavConfig,
    name: String,
) -> Result<RestoreReport> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let config = resolve_webdav(&state, config);
        let guard = restore_runtime_begin(&state.jobs)?;
        let mut conn = state
            .db
            .lock()
            .map_err(|_| AppError::Other("数据库连接不可用".into()))?;
        let report = backup::webdav_restore(&mut conn, &state.cover_dir, &config, &name)?;
        restore_runtime_finish(&conn, &state.jobs)?;
        drop(conn);
        drop(guard);

        if let Ok(mut cache) = state.text_cache.lock() {
            *cache = None;
        }
        Ok(report)
    })
    .await
    .map_err(|e| AppError::Other(format!("恢复任务失败: {e}")))?
}

// ---------------- 运行日志 ----------------

/// 前端把错误转进同一份日志。
///
/// 前端能看到的错误（IPC 失败、渲染异常）后端是不知道的，
/// 两边写同一个文件，排查时按时间排一遍就够了。
#[tauri::command]
pub fn log_frontend(level: String, message: String) {
    // 收到任何一条就等于「前端活着」，看门狗据此判断要不要报黑屏
    crate::logging::mark_front_alive();
    match level.as_str() {
        "error" => crate::logging::error("frontend", message),
        "warn" => crate::logging::warn("frontend", message),
        _ => crate::logging::info("frontend", message),
    }
}

/// 读日志尾部，供「设置 → 关于 → 查看日志」显示。
#[tauri::command]
pub fn read_log(max_lines: Option<usize>) -> String {
    crate::logging::tail(max_lines.unwrap_or(500).clamp(50, 5000))
}

/// 日志文件路径（找不到日志功能没起来时返回空）。
#[tauri::command]
pub fn log_path() -> Option<String> {
    crate::logging::path().map(|p| p.to_string_lossy().to_string())
}

// ---------------- 标注：书签 / 笔记 ----------------

/// 取一本书的标注。`kind` 省略时返回全部（书签 + 笔记）。
#[tauri::command]
pub fn list_annotations(
    state: State<'_, AppState>,
    id: String,
    kind: Option<String>,
) -> Result<Vec<Annotation>> {
    visible_book(&state, &id)?;
    let conn = lock_conn(&state)?;
    let kind = kind.as_deref().map(AnnotationKind::parse);
    db::list_annotations(&conn, &id, kind)
}

/// 新增一条标注（书签 / 高亮 / 笔记）。
///
/// 三者共用一张表、同一个入口，区别只在 `kind` 与字段用法：
/// - 书签：`locator` 即可，`label` 是备注；
/// - 高亮：`locator` 定章、`anchor` 定章内区间、`excerpt` 存原文；
/// - 笔记：在高亮的基础上再把正文放进 `label`。
///
/// `locator` 与「保存进度」同一个坐标，所以「跳到标注」和「跳到搜索结果」
/// 可以是同一段前端代码。
#[tauri::command]
pub fn add_annotation(
    state: State<'_, AppState>,
    id: String,
    kind: String,
    locator: Progress,
    label: Option<String>,
    excerpt: Option<String>,
    anchor: Option<Anchor>,
) -> Result<Annotation> {
    visible_book(&state, &id)?;
    let now = db::now_ts();
    let kind = AnnotationKind::parse(&kind);
    // 书签是「一个点」，带上区间没有意义，反而会让列表里的描述错位
    let anchor = match kind {
        AnnotationKind::Bookmark => None,
        _ => anchor,
    };
    let item = Annotation {
        id: crate::util::new_id(),
        book_id: id,
        kind,
        locator,
        label: label.filter(|s| !s.trim().is_empty()),
        excerpt: excerpt.filter(|s| !s.trim().is_empty()),
        anchor,
        created_at: now,
        updated_at: now,
    };
    let conn = lock_conn(&state)?;
    db::insert_annotation(&conn, &item)?;
    crate::logging::info(
        "annotation",
        format!("新增 {}（…{}）", item.kind.as_str(), item.id),
    );
    Ok(item)
}

/// 改书签备注（空字符串表示清空）。
#[tauri::command]
pub fn update_annotation_label(
    state: State<'_, AppState>,
    annotation_id: String,
    label: Option<String>,
) -> Result<()> {
    let book_id = annotation_book_id(&state, &annotation_id)?;
    visible_book(&state, &book_id)?;
    let conn = lock_conn(&state)?;
    let label = label.filter(|s| !s.trim().is_empty());
    db::update_annotation_label(&conn, &annotation_id, label.as_deref())
}

#[tauri::command]
pub fn delete_annotation(state: State<'_, AppState>, annotation_id: String) -> Result<()> {
    let book_id = annotation_book_id(&state, &annotation_id)?;
    visible_book(&state, &book_id)?;
    let conn = lock_conn(&state)?;
    db::delete_annotation(&conn, &annotation_id)?;
    crate::logging::info("annotation", format!("删除标注（…{annotation_id}）"));
    Ok(())
}

/// 标注属于哪本书。改 / 删之前要先拿它过一遍隐私守卫：
/// 否则锁定时仍能凭 id 删掉隐私书的书签，等于绕过可见性。
fn annotation_book_id(state: &State<'_, AppState>, annotation_id: &str) -> Result<String> {
    let conn = lock_conn(state)?;
    conn.query_row(
        "SELECT book_id FROM annotations WHERE id = ?1",
        rusqlite::params![annotation_id],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .ok_or_else(|| AppError::Other("标注不存在".into()))
}

/// 导出标注（书签 / 以后的高亮与笔记）到文本文件。
///
/// 由后端写文件而不是前端：`plugin-fs` 的写入受 scope 限制，
/// 用户在保存对话框里选的任意路径未必在白名单内；后端 `fs::write` 不受这一层限制。
/// 移动端由前端决定是否提供「保存」（安卓没有系统保存对话框，走「复制」）。
#[tauri::command]
pub fn export_annotations(
    state: State<'_, AppState>,
    id: String,
    path: String,
    format: String,
) -> Result<usize> {
    let book = visible_book(&state, &id)?;
    let items = {
        let conn = lock_conn(&state)?;
        db::list_annotations(&conn, &id, None)?
    };
    let body = match format.as_str() {
        // JSON 是唯一「能回导」的格式：Markdown / CSV 给人看，位置是四舍五入后的说法
        "json" => crate::annotations_export::to_json(&book, &items)?,
        "csv" => crate::annotations_export::to_csv(&items),
        _ => crate::annotations_export::to_markdown(&book.title, book.author.as_deref(), &items),
    };
    std::fs::write(&path, body.as_bytes())?;
    crate::logging::info(
        "annotation",
        format!("导出 {} 条到 {path}", items.len()),
    );
    Ok(items.len())
}

/// 回导结果。给用户的是一句「导入 12 条，跳过 3 条」，
/// 而不是一个整体成功——「跳过」才是重复导入时最该看见的数字。
#[derive(Debug, serde::Serialize)]
pub struct ImportReport {
    pub imported: usize,
    pub skipped: usize,
    pub total: usize,
    /// 文件里记的书名。与当前书不一致时前端可以提醒一句，但不阻止导入
    pub source_title: String,
}

/// 从 JSON 文件回导标注。
///
/// 去重规则：同一本书里，**类型 + 位置 + 锚点 + 备注 + 原文**全同视为同一条。
/// 只比其中几项都不够：同一页可能真的有两条不同备注的书签，
/// 而同一份文件导入两次必须一条都不增加。
#[tauri::command]
pub fn import_annotations(
    state: State<'_, AppState>,
    id: String,
    path: String,
) -> Result<ImportReport> {
    visible_book(&state, &id)?;
    // 标注文件本来只有几十 KB。读到几百 MB 的文件只可能是选错了，
    // 与其把内存吃满再报 JSON 错，不如提前说清楚。
    let size = std::fs::metadata(&path)?.len();
    if size > 20 * 1024 * 1024 {
        return Err(AppError::Other(format!(
            "这个文件有 {} MB，不像是标注文件",
            size / 1024 / 1024
        )));
    }
    let raw = std::fs::read_to_string(&path)?;
    let file = crate::annotations_export::parse_json(&raw)?;

    let conn = lock_conn(&state)?;
    let (imported, skipped) = import_into(&conn, &id, &file)?;
    let total = file.annotations.len();
    crate::logging::info(
        "annotation",
        format!("回导标注：导入 {imported} 条，跳过 {skipped} 条（来自 {path}）"),
    );
    Ok(ImportReport {
        imported,
        skipped,
        total,
        source_title: file.book.title,
    })
}

/// 真正的写入循环。抽出来是为了能脱离 Tauri 的 `State` 做单测：
/// 「导入两次不会翻倍」这条规则只有真跑一遍才验证得了。
fn import_into(
    conn: &rusqlite::Connection,
    book_id: &str,
    file: &crate::annotations_export::ExportFile,
) -> Result<(usize, usize)> {
    let existing = db::list_annotations(conn, book_id, None)?;
    let mut seen: std::collections::HashSet<String> = existing.iter().map(dedupe_key).collect();

    let now = db::now_ts();
    let mut imported = 0usize;
    let mut skipped = 0usize;

    for item in &file.annotations {
        // 书签没有锚点，别把文件里的脏数据带进来
        let anchor = match item.kind {
            AnnotationKind::Bookmark => None,
            _ => item.anchor.clone(),
        };
        let candidate = Annotation {
            id: crate::util::new_id(),
            book_id: book_id.to_string(),
            kind: item.kind,
            locator: item.locator.clone(),
            label: item.label.clone().filter(|s| !s.trim().is_empty()),
            excerpt: item.excerpt.clone().filter(|s| !s.trim().is_empty()),
            anchor,
            created_at: if item.created_at > 0 { item.created_at } else { now },
            updated_at: if item.updated_at > 0 { item.updated_at } else { now },
        };
        let key = dedupe_key(&candidate);
        if seen.contains(&key) {
            skipped += 1;
            continue;
        }
        db::insert_annotation(conn, &candidate)?;
        seen.insert(key);
        imported += 1;
    }
    Ok((imported, skipped))
}

/// 去重键：把参与比较的字段拼成一个字符串。序列化好的 JSON 就是最稳的规范形式。
fn dedupe_key(item: &Annotation) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        item.kind.as_str(),
        serde_json::to_string(&item.locator).unwrap_or_default(),
        serde_json::to_string(&item.anchor).unwrap_or_default(),
        item.label.as_deref().unwrap_or(""),
        item.excerpt.as_deref().unwrap_or(""),
    )
}

// ---------------- 批量导出 ----------------

/// 批量导出的结果。
///
/// 三个失败口分开报：文件不在本地、复制失败、无权导出（隐私书）。
/// 合成一个「失败 N 本」用户没法判断该去修哪一块。
#[derive(Debug, serde::Serialize)]
pub struct ExportBooksReport {
    /// 实际复制了几本
    pub copied: usize,
    /// 其中因重名改了文件名的有几本
    pub renamed: usize,
    /// 文件不在本地（已被移走 / 删除）的书名
    pub missing: Vec<String>,
    /// 复制失败的书名
    pub failed: Vec<String>,
    /// 因隐私书架未解锁而跳过的数量
    pub blocked: usize,
    pub total: usize,
}

/// 把选中的书**复制**一份到目标目录。原文件不动——这是「导出」，不是「导出并删除」。
///
/// 复制是重 IO（一本漫画可能几百 MB），放阻塞线程池；数据库锁只包住
/// 「查出路径」，复制全过程不持锁，书架与进度保存不必排队。
#[tauri::command]
pub async fn export_books(
    app: AppHandle,
    ids: Vec<String>,
    dir: String,
) -> Result<ExportBooksReport> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        export_books_blocking(&state, &ids, &dir)
    })
    .await
    .map_err(|e| AppError::Other(format!("导出任务异常：{e}")))?
}

fn export_books_blocking(
    state: &AppState,
    ids: &[String],
    dir: &str,
) -> Result<ExportBooksReport> {
    let target = std::path::Path::new(dir);
    if !target.is_dir() {
        return Err(AppError::Other("目标目录不存在".into()));
    }

    let mut report = empty_export_report(ids.len());
    // 锁内只做查询：把路径与书名取出来就放锁
    let plan = {
        let conn = lock_conn(state)?;
        plan_export(&conn, ids, &mut report)?
    };
    copy_plan(&plan, target, &mut report);

    crate::logging::info(
        "export",
        format!(
            "批量导出到 {dir}：成功 {} / 重名改名 {} / 缺失 {} / 失败 {}",
            report.copied,
            report.renamed,
            report.missing.len(),
            report.failed.len()
        ),
    );
    Ok(report)
}

fn empty_export_report(total: usize) -> ExportBooksReport {
    ExportBooksReport {
        copied: 0,
        renamed: 0,
        missing: Vec::new(),
        failed: Vec::new(),
        blocked: 0,
        total,
    }
}

/// 锁内只查库：返回「书名 + 源路径」清单，隐私书在此拦下。
fn plan_export(
    conn: &rusqlite::Connection,
    ids: &[String],
    report: &mut ExportBooksReport,
) -> Result<Vec<(String, String)>> {
    let mut plan = Vec::with_capacity(ids.len());
    for id in ids {
        // 隐私守卫：公开书架上的批量导出不该成为绕过「隐私书不可见」的出口
        match db::get_book(conn, id)? {
            Some(book) if !book.private => plan.push((book.title, book.path)),
            _ => report.blocked += 1,
        }
    }
    Ok(plan)
}

/// 锁外复制。抽出来是为了脱离 Tauri `State` 做单测——
/// 「文件不在本地要单独报」「同名要改名而不是覆盖」这两条都得真跑文件系统。
fn copy_plan(plan: &[(String, String)], target: &std::path::Path, report: &mut ExportBooksReport) {
    for (title, path) in plan {
        let source = std::path::Path::new(path);
        if !source.is_file() {
            report.missing.push(title.clone());
            continue;
        }

        let dest = crate::startup::unique_path(target, source);
        let renamed = dest.file_name() != source.file_name();
        match std::fs::copy(source, &dest) {
            Ok(_) => {
                report.copied += 1;
                if renamed {
                    report.renamed += 1;
                }
            }
            Err(_) => report.failed.push(title.clone()),
        }
    }
}

/// 单测入口：不分段，查询与复制一起做（测试里没有并发的必要）。
#[cfg(test)]
fn export_into(
    conn: &rusqlite::Connection,
    ids: &[String],
    target: &std::path::Path,
) -> Result<ExportBooksReport> {
    let mut report = empty_export_report(ids.len());
    let plan = plan_export(conn, ids, &mut report)?;
    copy_plan(&plan, target, &mut report);
    Ok(report)
}

// ---------------- 标签 ----------------

/// 侧栏用的标签清单（带可见书里的使用次数）。
#[tauri::command]
pub fn list_tags(state: State<'_, AppState>) -> Result<Vec<TagCount>> {
    let conn = lock_conn(&state)?;
    db::list_tags(&conn)
}

/// 每本书挂了哪些标签。一次取全量，前端建 Map——逐本查会打出几百次 IPC。
#[tauri::command]
pub fn list_tag_assignments(state: State<'_, AppState>) -> Result<Vec<(String, String)>> {
    let conn = lock_conn(&state)?;
    db::list_tag_assignments(&conn)
}

/// 覆盖一本书的标签。全量替换：调用方知道的永远是「这张卡现在有哪些标签」。
#[tauri::command]
pub fn set_book_tags(
    state: State<'_, AppState>,
    id: String,
    tags: Vec<String>,
) -> Result<Vec<String>> {
    visible_book(&state, &id)?;
    let conn = lock_conn(&state)?;
    let saved = db::set_book_tags(&conn, &id, &tags)?;
    crate::logging::info("tag", format!("更新标签（{} 个）", saved.len()));
    Ok(saved)
}

/// 删掉一个标签，连带所有书的关联。
#[tauri::command]
pub fn delete_tag(state: State<'_, AppState>, name: String) -> Result<()> {
    let conn = lock_conn(&state)?;
    db::delete_tag(&conn, &name)?;
    crate::logging::info("tag", format!("删除标签「{name}」"));
    Ok(())
}

// ---------------- 书内搜索 ----------------

/// 书内全文搜索。
///
/// 只覆盖「有纯文本」的格式：TXT / MOBI / FB2 / RTF / MHTML 扫解码后的正文，
/// HTML / MD / DOCX / XLSX 扫 HTML 本身（剥标签时保持字节偏移，见 `search.rs`）。
/// PDF 与漫画没有文字层，不在这条链路上（EPUB 走单独的逐章分支）。
#[tauri::command]
pub fn search_book(
    state: State<'_, AppState>,
    id: String,
    query: String,
) -> Result<Vec<SearchHit>> {
    let book = visible_book(&state, &id)?;
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let path = Path::new(&book.path);

    // HTML 族：阅读器拿到的就是这串 HTML，章节偏移也基于它。
    // 与阅读链路共用同一份缓存，不再为了搜一次书重解压整本 DOCX / XLSX。
    if matches!(
        book.format,
        BookFormat::Html | BookFormat::Markdown | BookFormat::Docx | BookFormat::Xlsx
    ) {
        let cache = rich_html(&state, &book)?;
        let meta = crate::html::book_from_html(&cache.html, "utf-8");
        let plain = crate::search::strip_tags_keep_offsets(&cache.html);
        return Ok(crate::search::search_text(
            &plain,
            &query,
            &meta.chapters,
            meta.total_bytes as u64,
            SEARCH_LIMIT,
        ));
    }

    if matches!(
        book.format,
        BookFormat::Txt
            | BookFormat::Fb2
            | BookFormat::Rtf
            | BookFormat::Mhtml
            | BookFormat::Mobi
            | BookFormat::Azw3
    ) {
        let (meta, full) = load_plain_text(&state, &id, path)?;
        return Ok(crate::search::search_text(
            &full,
            &query,
            &meta.chapters,
            meta.total_bytes as u64,
            SEARCH_LIMIT,
        ));
    }

    if book.format == BookFormat::Epub {
        let meta = crate::epub::open(path)?;
        // 归档只打开一次：逐章重开要反复解析 ZIP 中央目录，章一多就是秒级浪费
        let mut archive = crate::epub::open_archive(path)?;
        let mut hits: Vec<SearchHit> = Vec::new();
        // 逐章扫：命中够了就停，避免整本书全解压
        for (index, chapter) in meta.chapters.iter().enumerate() {
            if hits.len() >= SEARCH_LIMIT {
                break;
            }
            let Ok(html) = crate::epub::chapter_from(&mut archive, &chapter.href) else {
                // 单章解不出来不影响其余章节
                continue;
            };
            let more = crate::search::search_epub_chapter(
                &html,
                &query,
                &chapter.href,
                &chapter.title,
                index,
                SEARCH_LIMIT - hits.len(),
            );
            hits.extend(more);
        }
        crate::logging::info("search", format!("EPUB 命中 {} 条", hits.len()));
        return Ok(hits);
    }

    crate::logging::warn(
        "search",
        format!("{} 暂不支持书内搜索", book.format.as_str()),
    );
    Err(AppError::Other(
        "这个格式暂不支持书内搜索（PDF 与漫画没有文字层，需要 OCR 或另一套索引）".into(),
    ))
}

const SEARCH_LIMIT: usize = 200;

// ---------------- 隐私书架 ----------------

use crate::privacy::{self, PrivacyConfig};

#[derive(serde::Serialize)]
pub struct PrivacyStatus {
    pub enabled: bool,
    pub unlocked: bool,
    pub lock_after_minutes: i64,
    /// 只在解锁态下给出真实数量：锁定时连「有几本」都不该泄露
    pub private_books: i64,
}

#[tauri::command]
pub fn privacy_status(state: State<'_, AppState>) -> Result<PrivacyStatus> {
    let config = state.privacy_settings();
    let unlocked = state.unlocked();
    let private_books = if unlocked {
        let conn = lock_conn(&state)?;
        db::count_private(&conn)?
    } else {
        0
    };
    Ok(PrivacyStatus {
        enabled: config.enabled,
        unlocked,
        lock_after_minutes: config.lock_after_minutes,
        private_books,
    })
}

/// 启用隐私书架：设 PIN。已经启用时要求先关掉（避免悄悄换 PIN）。
#[tauri::command]
pub fn privacy_enable(
    state: State<'_, AppState>,
    pin: String,
    lock_after_minutes: i64,
) -> Result<()> {
    let pin = privacy::normalize_pin(&pin)?;
    let mut config = state.privacy_settings();
    if config.enabled {
        return Err(AppError::Other("隐私书架已启用，先关闭才能换 PIN".into()));
    }

    config.enabled = true;
    config.pin_hash = privacy::hash_pin(&pin)?;
    config.lock_after_minutes = lock_after_minutes.clamp(0, 240);
    state.set_privacy_config(config)?;
    crate::logging::info("privacy", "隐私书架已启用");

    // 刚设完就是解锁态：用户下一步通常就是往里放书
    if let Ok(mut session) = state.privacy.lock() {
        session.unlock();
    }
    Ok(())
}

#[tauri::command]
pub fn privacy_unlock(state: State<'_, AppState>, pin: String) -> Result<()> {
    let config = state.privacy_settings();
    if !config.enabled {
        return Err(AppError::Other("还没有启用隐私书架".into()));
    }

    {
        let session = state
            .privacy
            .lock()
            .map_err(|_| AppError::Other("会话不可用".into()))?;
        let wait = session.retry_after();
        if wait > std::time::Duration::ZERO {
            return Err(AppError::Other(format!(
                "尝试次数过多，{} 秒后再试",
                wait.as_secs().max(1)
            )));
        }
    }

    let pin = pin.trim();
    if privacy::verify_pin(pin, &config.pin_hash) {
        if let Ok(mut session) = state.privacy.lock() {
            session.unlock();
        }
        return Ok(());
    }

    let remaining = {
        let mut session = state
            .privacy
            .lock()
            .map_err(|_| AppError::Other("会话不可用".into()))?;
        session.record_failure();
        session.failures()
    };
    // 不告诉对方「还差几位」，只说还有几次机会——本地应用没有锁死，但也不该白送信息
    // 只记「第几次失败」，PIN 本身绝不进日志
    crate::logging::warn("privacy", format!("解锁失败（连续第 {remaining} 次）"));
    let left = (8i64 - remaining as i64).max(0);
    Err(AppError::Other(if left > 0 {
        format!("PIN 不正确，还可以试 {left} 次")
    } else {
        "PIN 不正确".to_string()
    }))
}

/// 改自动上锁时长。不需要 PIN：它不改变「谁能看到」，只改变「多久之后要再输一次」。
#[tauri::command]
pub fn privacy_set_lock_after(state: State<'_, AppState>, minutes: i64) -> Result<()> {
    let mut config = state.privacy_settings();
    if !config.enabled {
        return Err(AppError::Other("还没有启用隐私书架".into()));
    }
    config.lock_after_minutes = minutes.clamp(0, 240);
    state.set_privacy_config(config)
}

#[tauri::command]
pub fn privacy_lock(state: State<'_, AppState>) -> Result<()> {
    if let Ok(mut session) = state.privacy.lock() {
        session.lock();
        session.reset_failures();
    }
    // 正文缓存里可能有刚读过的隐私书；锁上就不该再留明文
    if let Ok(mut cache) = state.text_cache.lock() {
        *cache = None;
    }
    if let Ok(mut cache) = state.html_cache.lock() {
        *cache = None;
    }
    Ok(())
}

/// 关闭隐私书架。**书架里还有书就拒绝**：
/// 一键关闭把书全放回公开书架，是最容易让人后悔的操作。
#[tauri::command]
pub fn privacy_disable(state: State<'_, AppState>, pin: String) -> Result<()> {
    let config = state.privacy_settings();
    if !config.enabled {
        return Ok(());
    }
    if !privacy::verify_pin(pin.trim(), &config.pin_hash) {
        return Err(AppError::Other("PIN 不正确".into()));
    }

    {
        let conn = lock_conn(&state)?;
        let left = db::count_private(&conn)?;
        if left > 0 {
            return Err(AppError::Other(format!(
                "隐私书架里还有 {left} 本，先把它们移出再关闭"
            )));
        }
    }

    let cleared = PrivacyConfig::default();
    state.set_privacy_config(cleared)?;
    crate::logging::info("privacy", "隐私书架已关闭");
    if let Ok(mut session) = state.privacy.lock() {
        session.lock();
        session.reset_failures();
    }
    if let Ok(mut cache) = state.text_cache.lock() {
        *cache = None;
    }
    if let Ok(mut cache) = state.html_cache.lock() {
        *cache = None;
    }
    Ok(())
}

/// 隐私书架列表。锁定时直接拒绝——这里没有「返回空列表」这一说，
/// 空列表和「没有隐私书」在语义上没法区分，反而更让人困惑。
#[tauri::command]
pub fn privacy_list(state: State<'_, AppState>, query: Option<String>) -> Result<Vec<Book>> {
    if !state.unlocked() {
        return Err(AppError::Other("隐私书架已锁定".into()));
    }
    let conn = lock_conn(&state)?;
    db::list_private(&conn, query.as_deref())
}

/// 书架的封面目录。隐私书要挪到 private_covers/，不再和公开书混在一起。
fn private_cover_dir(state: &State<'_, AppState>) -> PathBuf {
    state.data_dir.join("private_covers")
}

/// 把封面在两个目录之间搬一次。搬失败返回 None，调用方把状态退回 pending。
fn move_cover(state: &State<'_, AppState>, id: &str, to_private: bool) -> Option<PathBuf> {
    let public = state.cover_dir.join(format!("{id}.jpg"));
    let hidden_dir = private_cover_dir(state);
    let hidden = hidden_dir.join(format!("{id}.jpg"));

    let (from, to) = if to_private {
        (public, hidden)
    } else {
        (hidden, public)
    };
    if !from.is_file() {
        return None;
    }

    if let Some(parent) = to.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::rename(&from, &to) {
        Ok(()) => Some(to),
        Err(_) => {
            // 跨设备 / 被占用时 rename 会失败，退回复制
            if std::fs::copy(&from, &to).is_ok() {
                let _ = std::fs::remove_file(&from);
                Some(to)
            } else {
                None
            }
        }
    }
}

fn set_privacy(state: &State<'_, AppState>, id: String, private: bool) -> Result<()> {
    if !state.unlocked() {
        return Err(AppError::Other("隐私书架已锁定".into()));
    }
    let book = visible_book(state, &id)?;

    {
        let conn = lock_conn(state)?;
        db::set_private(&conn, &id, private)?;
    }

    // 封面跟着走：留在公开目录里等于把「一眼能看到的内容」摊在明处
    let existing_state = book.cover_state;
    let path = move_cover(state, &id, private);
    let conn = lock_conn(state)?;
    match path {
        Some(p) => db::set_cover(&conn, &id, Some(&p.to_string_lossy()), existing_state)?,
        None => {
            // 本来就没有封面（TXT / PDF）就别硬造一个错误状态
            let keep = if book.cover_path.is_some() {
                crate::models::CoverState::Pending
            } else {
                existing_state
            };
            db::set_cover(&conn, &id, None, keep)?;
        }
    }
    Ok(())
}

/// 把书移进隐私书架。
#[tauri::command]
pub fn privacy_move(state: State<'_, AppState>, id: String) -> Result<()> {
    set_privacy(&state, id, true)
}

/// 批量移入 / 移出隐私书架。
///
/// 逐本走 `set_privacy`：封面搬移、封面状态回填这些副作用只在那一处实现，
/// 批量入口再复制一份迟早会漏。单本失败不中断整批，返回真正成功的本数。
#[tauri::command]
pub fn privacy_move_many(
    state: State<'_, AppState>,
    ids: Vec<String>,
    private: bool,
) -> Result<usize> {
    if !state.unlocked() {
        return Err(AppError::Other("隐私书架已锁定".into()));
    }
    let total = ids.len();
    let mut moved = 0;
    for id in ids {
        match set_privacy(&state, id, private) {
            Ok(()) => moved += 1,
            Err(e) => crate::logging::warn("privacy", format!("批量{}失败：{e}", if private { "移入" } else { "移出" })),
        }
    }
    crate::logging::info(
        "privacy",
        format!(
            "批量{}：{moved}/{total} 本",
            if private { "移入隐私" } else { "移出隐私" }
        ),
    );
    Ok(moved)
}

/// 移出隐私书架（回到公开书架）。
#[tauri::command]
pub fn privacy_release(state: State<'_, AppState>, id: String) -> Result<()> {
    set_privacy(&state, id, false)
}

/// 双击打开时，前端挂载后取一次「该打开哪本书」，取完即清。
#[tauri::command]
pub fn take_startup_book(state: State<'_, AppState>) -> Option<String> {
    // 冷启动：argv 里带的文件在 setup 阶段已经收下，这里直接取 id
    if let Some(id) = crate::startup::take_pending(&state) {
        return Some(id);
    }

    /*
     * Android：「用其他应用打开」没有 argv。Kotlin 主 Activity 把文件复制到 cache 后
     * 排进队列，前端每次回到前台都会来问一次——所以热启动（应用已在后台）
     * 同样走这条，不需要额外的原生回调。
     */
    #[cfg(target_os = "android")]
    {
        let state = state.inner();
        let conn = state.db.lock().ok()?;
        if let Some(book) = crate::startup::take_incoming(state, &conn) {
            // absorb 顺手写了冷启动槽；这里直接返回 id，别再让挂载逻辑重开一次
            if let Ok(mut slot) = state.startup_book.lock() {
                *slot = None;
            }
            return Some(book.id);
        }
    }

    None
}

// ---------------- 翻译任务 ----------------

/*
 * 这一层的职责只有三件：拿锁、调 `jobs::`、把结果交给前端。
 * 状态规则、幂等、墓碑、删书闸门的判定全在 `jobs.rs` 里——命令层写一遍规则，
 * 单测就得对着 Tauri 的 State 造一遍夹具，那是给自己找麻烦。
 *
 * 锁序：**lifecycle → db**。下面所有命令都先拿生命周期锁再锁数据库，反过来会死锁。
 */

#[tauri::command]
pub fn create_translation_job(
    state: State<'_, AppState>,
    input: crate::jobs::CreateInput,
) -> Result<crate::jobs::CreateOutcome> {
    let leases = state.jobs.lifecycle.lock();
    let conn = lock_conn(&state)?;
    let outcome = crate::jobs::create(&conn, &leases, input)?;
    drop(conn);
    drop(leases);
    // 只有真新建了才需要叫醒：命中既有任务时，它要么在跑（已在锁里），要么被暂停/失败了
    if outcome.created {
        state.jobs.notify();
    }
    Ok(outcome)
}

#[tauri::command]
pub fn get_translation_job(
    state: State<'_, AppState>,
    id: String,
) -> Result<crate::jobs::JobDetail> {
    let conn = lock_conn(&state)?;
    crate::jobs::get(&conn, &id)
}

#[tauri::command]
pub fn list_translation_jobs(
    state: State<'_, AppState>,
    book_id: Option<String>,
) -> Result<Vec<crate::jobs::JobSummary>> {
    let conn = lock_conn(&state)?;
    crate::jobs::list(&conn, book_id.as_deref())
}

/// 暂停 / 继续 / 取消 / 重试共用一条命令，靠 `action` 区分。
///
/// 拆成四条也行，但它们做的事一模一样（按状态机改一个状态、回一份概览），
/// 拆开只会让「允许的起始状态」这份规则多出四个入口去维护。
#[tauri::command]
pub fn act_on_translation_job(
    state: State<'_, AppState>,
    id: String,
    action: String,
) -> Result<crate::jobs::JobSummary> {
    let action = match action.as_str() {
        "pause" => crate::jobs::JobAction::Pause,
        "resume" => crate::jobs::JobAction::Resume,
        "cancel" => crate::jobs::JobAction::Cancel,
        "retry" => crate::jobs::JobAction::Retry,
        other => return Err(AppError::Other(format!("不认识的任务操作：{other}"))),
    };
    let conn = lock_conn(&state)?;
    let result = if action == crate::jobs::JobAction::Retry {
        crate::jobs::retry(&conn, &id)?
    } else {
        crate::jobs::simple_action(&conn, &id, action)?
    };
    drop(conn);

    /*
     * 数据库已经是准的了，旗子只是让 worker **早点**看到：
     * 暂停要打断 6 秒的退避，继续/重试要让空闲的 worker 别等满 30 秒轮询。
     * 位子顺序反了也不会出错——批次边界那次读库照样能看见。
     */
    match action {
        crate::jobs::JobAction::Pause => {
            if let Some(control) = state.jobs.control_of(&id) {
                control.request_pause();
            }
        }
        crate::jobs::JobAction::Cancel => {
            if let Some(control) = state.jobs.control_of(&id) {
                control.request_cancel();
            }
        }
        // 继续 / 重试：旧旗子必须清掉，否则一进循环就又被自己的旗子停住。
        // 注意是 **clear 而不是 remove**——worker 手里可能正握着一份旧控制块，
        // 从表里删掉不会影响它，只有把旗子清零才管用。
        crate::jobs::JobAction::Resume | crate::jobs::JobAction::Retry => {
            match state.jobs.control_of(&id) {
                Some(control) => control.clear(),
                None => state.jobs.drop_control(&id),
            }
        }
    }
    state.jobs.notify();
    Ok(result)
}

#[tauri::command]
pub fn delete_translation_job(
    state: State<'_, AppState>,
    id: String,
) -> Result<crate::jobs::DeleteOutcome> {
    let outcome = {
        let leases = state.jobs.lifecycle.lock();
        let conn = lock_conn(&state)?;
        crate::jobs::delete(&conn, &leases, &id)?
    };
    if outcome.cancelling {
        if let Some(control) = state.jobs.control_of(&id) {
            control.request_cancel();
        }
        state.jobs.notify();
    }
    Ok(outcome)
}

/// 一个任务的逐批原文与译文。
///
/// 单独一条命令，不进 `get_translation_job`：进度事件每秒都可能来一次，
/// 跟着它传几百 KB 的正文会让 IPC 变成瓶颈，而那一刻前端只需要「第几批好了」。
#[tauri::command]
pub fn translation_job_text(
    state: State<'_, AppState>,
    id: String,
    since_seq: Option<i64>,
) -> Result<Vec<crate::jobs::BatchText>> {
    let conn = lock_conn(&state)?;
    crate::jobs::job_text(&conn, &id, since_seq)
}

/// 某一章正文内嵌要显示的译文。
///
/// 按章取，而不是整本书只认一个任务：每章独立成任务，翻下一章时
/// 不能让上一章的内嵌译文消失。`target / kind / mode` 由前端传当前设置，
/// 用来避免切换目标语言后仍显示旧语言的译文。
#[tauri::command]
pub fn translation_chapter_text(
    state: State<'_, AppState>,
    book_id: String,
    chapter_ref: String,
    target: Option<String>,
    kind: Option<String>,
    mode: Option<String>,
    since_seq: Option<i64>,
) -> Result<Option<crate::jobs::ChapterTranslation>> {
    let conn = lock_conn(&state)?;
    crate::jobs::chapter_text(
        &conn,
        &book_id,
        &chapter_ref,
        target.as_deref(),
        kind.as_deref(),
        mode.as_deref(),
        since_seq,
    )
}

/// worker 健康状态。
/// 「halted 只发一次事件」不够：事件不留历史，前端错过就永远以为在跑。
/// 所以事件负责实时、这条命令负责补齐（挂载时查一次，之后每次开面板再查）。
#[tauri::command]
pub fn get_translation_worker_status(state: State<'_, AppState>) -> crate::jobs::WorkerStatus {
    state.jobs.status()
}

/// 同时翻译的任务数。默认 1；调低不会中断在跑的任务，只是不再抢新的。
#[tauri::command]
pub fn set_translation_concurrency(state: State<'_, AppState>, max: usize) {
    state.jobs.set_max_concurrency(max);
}

// ---------------- 应用生命周期 ----------------

/// 退出应用。Android 上用于「返回键走到栈底」时主动结束 Activity，
/// 否则我们自己接管了 back-button 事件后，系统不会再自动退出。
#[tauri::command]
pub fn quit_app(app: AppHandle) {
    app.exit(0);
}

#[cfg(test)]
mod managed_copy_tests {
    use super::managed_copy;
    use std::path::Path;

    #[test]
    fn copies_inside_data_dir_are_managed() {
        let data = Path::new("/data/user/0/app");
        assert!(managed_copy(data, Path::new("/data/user/0/app/inbox/a.epub")));
        assert!(managed_copy(data, Path::new("/data/user/0/app/books/b.pdf")));
    }

    /// 用户自己的文件绝不能删：扫描目录里的书、以及名字只差一个字的别的目录
    #[test]
    fn user_files_outside_are_untouched() {
        let data = Path::new("/data/user/0/app");
        assert!(!managed_copy(
            data,
            Path::new("/storage/emulated/0/Download/a.epub")
        ));
        // 前缀是路径组件比较，不是字符串比较：app2 不算 app 里面
        assert!(!managed_copy(data, Path::new("/data/user/0/app2/inbox/a.epub")));
    }

    /// 随包说明排除在外：删了文件下次启动还会写回内容，只在磁盘上留孤儿
    #[test]
    fn bundled_manual_is_excluded() {
        let data = Path::new("/data/user/0/app");
        assert!(!managed_copy(data, Path::new("/data/user/0/app/manual/x.md")));
    }
}

#[cfg(test)]
mod export_books_tests {
    use super::*;
    use crate::models::{BookStatus, CoverState};

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("cenro-export-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed(conn: &rusqlite::Connection, root: &std::path::Path, id: &str, private: bool) -> String {
        let path = root.join(format!("{id}.txt"));
        std::fs::write(&path, b"hello").unwrap();
        let book = Book {
            id: id.into(),
            book_type: BookType::Novel,
            format: BookFormat::Txt,
            path: path.to_string_lossy().into_owned(),
            size: 5,
            mtime: 0,
            title: id.into(),
            author: None,
            cover_path: None,
            cover_state: CoverState::Pending,
            meta_locked: false,
            status: BookStatus::Ok,
            private: false,
            missing: false,
            progress: None,
            metadata: None,
            added_at: 1,
            last_read_at: None,
        };
        conn.execute(
            r#"INSERT INTO books (id, type, format, path, size, mtime, title, added_at, private)
               VALUES (?1,'novel','txt',?2,5,0,?3,1,?4)"#,
            rusqlite::params![id, book.path, id, if private { 1 } else { 0 }],
        )
        .unwrap();
        id.to_string()
    }

    fn db_with(root: &std::path::Path, ids: &[(&str, bool)]) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        db::init(&conn).unwrap();
        for (id, private) in ids {
            seed(&conn, root, id, *private);
        }
        conn
    }

    #[test]
    fn copies_files_and_skips_private() {
        let root = temp_dir("copy");
        let out = temp_dir("copy-out");
        let conn = db_with(&root, &[("a", false), ("b", false), ("p", true)]);

        let ids = vec!["a".to_string(), "b".to_string(), "p".to_string()];
        let report = export_into(&conn, &ids, &out).unwrap();
        assert_eq!(report.copied, 2);
        assert_eq!(report.blocked, 1);
        assert_eq!(report.total, 3);
        assert!(out.join("a.txt").is_file() && out.join("b.txt").is_file());
        assert!(!out.join("p.txt").exists());
        // 原文件不动
        assert!(root.join("a.txt").is_file());
    }

    #[test]
    fn same_name_gets_a_suffix_instead_of_overwriting() {
        let root = temp_dir("dup");
        let out = temp_dir("dup-out");
        let conn = db_with(&root, &[("a", false)]);

        export_into(&conn, &["a".to_string()], &out).unwrap();
        let second = export_into(&conn, &["a".to_string()], &out).unwrap();
        assert_eq!(second.copied, 1);
        assert_eq!(second.renamed, 1);
        assert!(out.join("a(1).txt").is_file());
    }

    #[test]
    fn reports_missing_files_without_aborting() {
        let root = temp_dir("missing");
        let out = temp_dir("missing-out");
        let conn = db_with(&root, &[("a", false), ("b", false)]);
        std::fs::remove_file(root.join("a.txt")).unwrap();

        let report = export_into(&conn, &["a".to_string(), "b".to_string()], &out).unwrap();
        assert_eq!(report.copied, 1);
        assert_eq!(report.missing, vec!["a".to_string()]);
        assert!(out.join("b.txt").is_file());
    }
}

#[cfg(test)]
mod rich_html_cache_tests {
    use super::*;
    use crate::models::{BookStatus, CoverState};
    use std::sync::{Arc, Mutex};

    fn fixture() -> (AppState, Book, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("cenro-html-cache-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("book.html");
        std::fs::write(&path, "<h1>第一章</h1><p>甲</p><h1>第二章</h1><p>乙</p>").unwrap();

        let conn = db::open(&dir.join("test.db")).unwrap();
        db::init(&conn).unwrap();

        let state = AppState {
            db: Arc::new(Mutex::new(conn)),
            cover_dir: dir.join("covers"),
            text_cache: Mutex::new(None),
            html_cache: Mutex::new(None),
            comic_cache: dir.join("comic"),
            epub_cache: dir.join("epub"),
            data_dir: dir.clone(),
            backup_dir: dir.join("backups"),
            startup_book: Mutex::new(None),
            ocr: crate::ocr::Ocr::new(),
            privacy: Mutex::new(crate::privacy::Session::default()),
            privacy_config: Mutex::new(crate::privacy::PrivacyConfig::default()),
            jobs: Arc::new(crate::jobs::JobRuntime::new()),
        };

        let book = Book {
            id: "b1".into(),
            book_type: BookType::Doc,
            format: BookFormat::Html,
            path: path.to_string_lossy().into_owned(),
            size: 0,
            mtime: 0,
            title: "测试".into(),
            author: None,
            cover_path: None,
            cover_state: CoverState::Pending,
            meta_locked: false,
            status: BookStatus::Ok,
            private: false,
            missing: false,
            progress: None,
            metadata: None,
            added_at: 0,
            last_read_at: None,
        };
        (state, book, dir)
    }

    #[test]
    fn reuses_converted_html_until_mtime_changes() {
        let (state, book, dir) = fixture();
        let first = rich_html(&state, &book).unwrap();
        let second = rich_html(&state, &book).unwrap();
        assert!(Arc::ptr_eq(&first, &second), "同一文件应命中缓存");

        std::fs::write(&book.path, "<h1>改过</h1><p>新内容</p>").unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&book.path)
            .unwrap();
        file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();

        let third = rich_html(&state, &book).unwrap();
        assert!(!Arc::ptr_eq(&first, &third), "mtime 变了必须重新转换");
        assert!(third.html.contains("新内容"));
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod annotation_dedupe_tests {
    use super::*;
    use crate::models::{Anchor, BookStatus, CoverState};

    fn item(label: Option<&str>, start: u32) -> Annotation {
        Annotation {
            id: "x".into(),
            book_id: "b1".into(),
            kind: AnnotationKind::Highlight,
            locator: Progress::Text { offset: 100, chapter: 1, total: 1000 },
            label: label.map(|s| s.to_string()),
            excerpt: Some("原文".into()),
            anchor: Some(Anchor::text(start, 4)),
            created_at: 1,
            updated_at: 1,
        }
    }

    fn seed_db() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        db::init(&conn).unwrap();
        let book = Book {
            id: "b1".into(),
            book_type: BookType::Novel,
            format: BookFormat::Txt,
            path: "/tmp/b1.txt".into(),
            size: 1,
            mtime: 0,
            title: "测试书".into(),
            author: None,
            cover_path: None,
            cover_state: CoverState::Pending,
            meta_locked: false,
            status: BookStatus::Ok,
            private: false,
            missing: false,
            progress: None,
            metadata: None,
            added_at: 1,
            last_read_at: None,
        };
        db::upsert_book(&conn, &book).unwrap();
        conn
    }

    #[test]
    fn importing_twice_does_not_duplicate() {
        let conn = seed_db();
        let file = crate::annotations_export::ExportFile {
            format: "cenro.annotations".into(),
            version: 1,
            book: crate::annotations_export::ExportBook {
                title: "测试书".into(),
                author: None,
                format: "txt".into(),
            },
            exported_at: 0,
            annotations: vec![
                crate::annotations_export::ExportItem {
                    kind: AnnotationKind::Highlight,
                    locator: Progress::Text { offset: 100, chapter: 1, total: 1000 },
                    label: Some("第一条".into()),
                    excerpt: Some("原文".into()),
                    anchor: Some(Anchor::text(10, 4)),
                    created_at: 1_700_000_000,
                    updated_at: 1_700_000_000,
                },
                crate::annotations_export::ExportItem {
                    kind: AnnotationKind::Bookmark,
                    locator: Progress::Text { offset: 200, chapter: 1, total: 1000 },
                    label: Some("书签".into()),
                    excerpt: None,
                    anchor: None,
                    created_at: 0,
                    updated_at: 0,
                },
            ],
        };

        let (imported, skipped) = import_into(&conn, "b1", &file).unwrap();
        assert_eq!((imported, skipped), (2, 0));
        assert_eq!(db::list_annotations(&conn, "b1", None).unwrap().len(), 2);

        // 第二遍：一条都不该新增
        let (imported, skipped) = import_into(&conn, "b1", &file).unwrap();
        assert_eq!((imported, skipped), (0, 2));
        assert_eq!(db::list_annotations(&conn, "b1", None).unwrap().len(), 2);
    }

    #[test]
    fn same_annotation_gets_same_key() {
        // 重复导入同一份文件时，这条必须被判成「已存在」
        assert_eq!(dedupe_key(&item(Some("备注"), 10)), dedupe_key(&item(Some("备注"), 10)));
    }

    #[test]
    fn notes_and_positions_are_part_of_the_key() {
        assert_ne!(dedupe_key(&item(Some("A"), 10)), dedupe_key(&item(Some("B"), 10)));
        assert_ne!(dedupe_key(&item(Some("A"), 10)), dedupe_key(&item(Some("A"), 20)));
        // 空备注与无备注视作同一件事：导入前会把空串洗成 None，键也必须一致
        assert_eq!(dedupe_key(&item(None, 10)), dedupe_key(&item(Some(""), 10)));
    }
}

// ---------------- 扫描件 OCR ----------------
//
// 图片由前端 pdf.js 渲染后传进来（Rust 侧没有 PDF 引擎），这里只做「认字 + 落库」。
// 逐页调用而不是整本一次：单页失败不会拖垮整本，进度也能按页汇报。

#[derive(serde::Serialize)]
pub struct OcrInfo {
    /// 模型已内嵌进二进制，正常情况恒为 true；留给「将来换成外置模型」用
    ready: bool,
    bytes: u64,
    engine: String,
}

#[tauri::command]
pub fn ocr_info(state: State<'_, AppState>) -> OcrInfo {
    OcrInfo {
        ready: true,
        bytes: state.ocr.models_bytes(),
        engine: crate::ocr::ENGINE_ID.to_string(),
    }
}

#[derive(serde::Serialize)]
pub struct OcrStatus {
    total: i64,
    done: i64,
    status: String,
    /// 已落库的页数（可能大于 done：换模型重跑时会先清）
    pages: i64,
}

fn read_status(conn: &rusqlite::Connection, id: &str) -> Result<OcrStatus> {
    let pages: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ocr_pages WHERE book_id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let job = conn
        .query_row(
            "SELECT total, done, status FROM ocr_jobs WHERE book_id = ?1",
            [id],
            |r| {
                Ok(OcrStatus {
                    total: r.get(0)?,
                    done: r.get(1)?,
                    status: r.get(2)?,
                    pages,
                })
            },
        )
        .optional()?;
    Ok(job.unwrap_or(OcrStatus {
        total: 0,
        done: 0,
        status: "idle".into(),
        pages,
    }))
}

#[tauri::command]
pub fn ocr_status(state: State<'_, AppState>, id: String) -> Result<OcrStatus> {
    visible_book(&state, &id)?;
    let conn = state.db.lock().map_err(|_| AppError::Other("数据库忙".into()))?;
    read_status(&conn, &id)
}

/// 开始建索引：清掉旧结果、记下总页数。
///
/// 换模型重跑也走这里——`ocr_pages` 先清空，避免新旧模型的结果混在一张表里。
#[tauri::command]
pub fn ocr_begin(state: State<'_, AppState>, id: String, total: i64) -> Result<OcrStatus> {
    visible_book(&state, &id)?;
    let conn = state.db.lock().map_err(|_| AppError::Other("数据库忙".into()))?;
    crate::ocr::clear_book(&conn, &id)?;
    conn.execute(
        "INSERT INTO ocr_jobs (book_id, total, done, status, engine, updated_at)
         VALUES (?1, ?2, 0, 'running', ?3, ?4)
         ON CONFLICT(book_id) DO UPDATE SET
           total = excluded.total, done = 0, status = 'running',
           engine = excluded.engine, updated_at = excluded.updated_at",
        rusqlite::params![id, total, crate::ocr::ENGINE_ID, crate::ocr::now_secs()],
    )?;
    read_status(&conn, &id)
}

#[derive(serde::Serialize)]
pub struct OcrPageResult {
    chars: i64,
    done: i64,
}

/// 识别一页并落库。`jpeg` 是 base64（前端 `canvas.toDataURL` 去掉前缀后的部分）。
#[tauri::command]
pub async fn ocr_page(
    app: AppHandle,
    id: String,
    page: i64,
    jpeg: String,
) -> Result<OcrPageResult> {
    /*
     * 必须挪出主线程：base64 解码 + 解码位图 + 推理是几百毫秒的纯 CPU，
     * 同步 command 会在这段时间冻住整个界面（翻页、滚动全停）。
     * 项目里 scan / backup / webdav 早就是这个写法，这里是遗留的漏网。
     */
    tauri::async_runtime::spawn_blocking(move || ocr_page_blocking(app, id, page, jpeg))
        .await
        .map_err(|e| AppError::Other(format!("识图任务失败：{e}")))?
}

fn ocr_page_blocking(
    app: AppHandle,
    id: String,
    page: i64,
    jpeg: String,
) -> Result<OcrPageResult> {
    use base64::Engine as _;
    let state = app.state::<AppState>();
    visible_book(&state, &id)?;

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(jpeg.as_bytes())
        .map_err(|e| AppError::Other(format!("图片解码失败：{e}")))?;
    let img = image::load_from_memory(&bytes)?;

    // 识别期间不放数据库锁：一页要几百毫秒，锁着会卡住别处的读写
    let text = state.ocr.recognize(&img)?;

    let conn = state.db.lock().map_err(|_| AppError::Other("数据库忙".into()))?;
    crate::ocr::save_page(&conn, &id, page, &text)?;
    conn.execute(
        "UPDATE ocr_jobs SET done = (SELECT COUNT(*) FROM ocr_pages WHERE book_id = ?1),
                updated_at = ?2 WHERE book_id = ?1",
        rusqlite::params![id, crate::ocr::now_secs()],
    )?;
    let done: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ocr_pages WHERE book_id = ?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    Ok(OcrPageResult {
        chars: text.chars().count() as i64,
        done,
    })
}

#[tauri::command]
pub fn ocr_finish(state: State<'_, AppState>, id: String, status: String) -> Result<OcrStatus> {
    visible_book(&state, &id)?;
    let conn = state.db.lock().map_err(|_| AppError::Other("数据库忙".into()))?;
    conn.execute(
        "UPDATE ocr_jobs SET status = ?2, updated_at = ?3 WHERE book_id = ?1",
        rusqlite::params![id, status, crate::ocr::now_secs()],
    )?;
    read_status(&conn, &id)
}

#[derive(serde::Serialize)]
pub struct OcrHit {
    pub page: i64,
    pub snippet: String,
}

/// 在已建索引的页里找词。大小写与全角按「去空白后包含」粗略匹配即可——
/// 扫描件的文本本来就有零星错字，严格匹配反而让用户搜不到。
#[tauri::command]
pub fn ocr_search(state: State<'_, AppState>, id: String, query: String) -> Result<Vec<OcrHit>> {
    visible_book(&state, &id)?;
    let needle = query.trim().to_string();
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let conn = state.db.lock().map_err(|_| AppError::Other("数据库忙".into()))?;
    let mut stmt =
        conn.prepare("SELECT page, text FROM ocr_pages WHERE book_id = ?1 ORDER BY page")?;
    let rows = stmt.query_map([&id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;

    let mut hits = Vec::new();
    for row in rows {
        let (page, text) = row?;
        if let Some(snippet) = crate::ocr::find_in_page(&text, &needle, 24) {
            hits.push(OcrHit { page, snippet });
            if hits.len() >= 100 {
                break;
            }
        }
    }
    Ok(hits)
}

#[derive(serde::Serialize)]
pub struct OcrBlocks {
    width: u32,
    height: u32,
    blocks: Vec<crate::ocr::Block>,
}

/// 识别一张图并返回**带坐标**的文字块（不落库）。
///
/// 给漫画用：气泡要按原位覆盖译文，光有字符串没用。
/// `vertical` 打开时多跑一遍旋转推理，日漫竖排才认得出。
#[tauri::command]
pub fn ocr_blocks(
    state: State<'_, AppState>,
    id: String,
    jpeg: String,
    vertical: bool,
) -> Result<OcrBlocks> {
    use base64::Engine as _;
    visible_book(&state, &id)?;

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(jpeg.as_bytes())
        .map_err(|e| AppError::Other(format!("图片解码失败：{e}")))?;
    let img = image::load_from_memory(&bytes)?;
    let (width, height) = (img.width(), img.height());
    let blocks = state.ocr.recognize_blocks(&img, vertical)?;
    // 原图尺寸一起回去：前端要按显示尺寸换算百分比，不然框会飘
    Ok(OcrBlocks {
        width,
        height,
        blocks,
    })
}

/// 批量翻译（OpenAI 兼容端点）。CSP 不放行外网，所以必须走后端。
///
/// **必须挪出主线程**：单次请求最长 90 秒，同步命令会占住事件循环，
/// 翻译漫画页时窗口拖不动、设置页点不开。与 OCR 走同一条 `spawn_blocking`。
///
/// `use_cache = false` 只给「测试连接」用：那是在问服务现在通不通，
/// 不是「这句话以前翻过什么」。绕过缓存时不写缓存。
#[tauri::command]
pub async fn translate_texts(
    state: State<'_, AppState>,
    texts: Vec<String>,
    config: crate::translate::TranslateConfig,
    use_cache: Option<bool>,
) -> Result<crate::translate::TranslateOutcome> {
    let db = std::sync::Arc::clone(&state.db);
    let data_dir = state.data_dir.clone();

    tauri::async_runtime::spawn_blocking(move || {
        /*
         * Key 由后端自己补。前端只负责「保存 / 清除」，不再持有明文——
         * 这样前端日志、开发者工具、将来任何一条「导出偏好」都漏不出凭据。
         * 显式传来的 api_key 仍然优先，给「保存前先试一下」这种用法留口子。
         */
        let mut config = config;
        if config.api_key.trim().is_empty() {
            if let Some(key) = crate::secrets::get(&data_dir) {
                config.api_key = key;
            }
        }

        // 三段式在 translate.rs 里：查缓存（持锁）→ 网络（**不持锁**）→ 写缓存（持锁）。
        // 放在那边是为了能被单测直接调用，不必为一条规则造 Tauri State 夹具。
        crate::translate::translate_with_db_mode(
            &db,
            &config,
            &texts,
            use_cache.unwrap_or(true),
        )
    })
    .await
    .map_err(|e| AppError::Other(format!("翻译线程异常：{e}")))?
}

/// 探测本机的翻译服务。只在用户点「自动检测」时调用——
/// 模块里没有任何启动路径会碰它（见 `probe.rs` 顶部三条约束）。
#[tauri::command]
pub fn probe_translation_services() -> crate::probe::ProbeReport {
    crate::probe::probe_all(cfg!(target_os = "android") || cfg!(target_os = "ios"))
}

/// 双语导出的结果。`path` 是写出的新文件，不自动导入书架——
/// 「导出」不该偷偷改动用户的书库，想读就在书架里手动导入。
#[derive(Debug, serde::Serialize)]
pub struct BilingualExportReport {
    pub path: String,
    /// 本次导出的目标语言（设置页原文），用于确认没有混入别的语言
    pub target_lang: String,
    /// 写进每个译文 span 的 xml:lang
    pub xml_lang: String,
    /// 改写了多少章
    pub chapters: usize,
    /// 插进去多少段译文
    pub blocks: usize,
    /// 原文对不上而跳过的段数
    pub skipped: usize,
    /// 汇总了多少个同配置任务
    pub job_count: usize,
    /// 从读库到写完文件的耗时，供性能记录
    pub elapsed_ms: u64,
    pub warnings: Vec<String>,
}

/// 锁内读到的纯数据快照。**不带任何数据库连接**：ZIP 处理期间必须无锁。
#[derive(Debug)]
struct BilingualSnapshot {
    book_path: String,
    book_title: String,
    job_ids: Vec<String>,
    batches: Vec<crate::epub_export::ChapterTranslation>,
    config: crate::jobs::ExportConfig,
    xml_lang: String,
}

/// 读导出所需的一切。必须在数据库锁内调用，返回的快照可以带出锁外。
///
/// 配置隔离：以用户点击的 `job_id` 为基准，只汇总 `target / kind / mode /
/// prompt_version` 相同的任务。endpoint 与 model 不参与分组——换了推理服务后
/// 继续翻下一章是正常用法，硬隔离会得到缺章的书。
fn bilingual_snapshot(conn: &rusqlite::Connection, job_id: &str) -> Result<BilingualSnapshot> {
    let book_id: String = conn
        .query_row(
            "SELECT book_id FROM translation_jobs WHERE id = ?1",
            [job_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| AppError::Other("这个任务已经不在了".into()))?;
    let book = db::get_book(conn, &book_id)?
        .ok_or_else(|| AppError::Other("这本书已经不在书架里".into()))?;
    if book.format != BookFormat::Epub {
        return Err(AppError::Other(
            "只有 EPUB 能导出双语版；TXT / PDF 的译文请在任务面板里读".into(),
        ));
    }

    let config = crate::jobs::export_config_of(conn, job_id)?;
    let xml_lang = crate::epub_export::xml_lang_of(&config.target)?.to_string();
    let job_ids = crate::jobs::export_job_ids(conn, &book_id, &config)?;

    let mut batches = Vec::new();
    for id in &job_ids {
        for b in crate::jobs::job_text(conn, id, None)? {
            if b.status != "completed" {
                continue;
            }
            batches.push(crate::epub_export::ChapterTranslation {
                chapter_ref: b.chapter_ref.unwrap_or_default(),
                block_index: b.block_index.unwrap_or(0).max(0) as usize,
                source: b.source,
                translated: b.translated,
            });
        }
    }
    if batches.is_empty() {
        return Err(AppError::Other(
            "这本书还没有同配置的译完批次，先翻一章再导出".into(),
        ));
    }

    Ok(BilingualSnapshot {
        book_path: book.path,
        book_title: book.title,
        job_ids,
        batches,
        config,
        xml_lang,
    })
}

/// 可被单测直接调用的可测试路径：接受 `Arc<Mutex<Connection>>` 而不是 Tauri State。
///
/// 数据库锁只覆盖 `bilingual_snapshot`。ZIP 解包、XHTML 改写、打包全部在锁外——
/// 一本几十 MB 的书导出时，书架、进度保存、标注都不该排队等它。
fn export_with_db(
    db: &std::sync::Arc<std::sync::Mutex<rusqlite::Connection>>,
    job_id: &str,
    dir: &std::path::Path,
) -> Result<BilingualExportReport> {
    let started = std::time::Instant::now();
    let snap = {
        let conn = db
            .lock()
            .map_err(|_| AppError::Other("数据库忙".into()))?;
        bilingual_snapshot(&conn, job_id)?
    };

    let source = std::path::Path::new(&snap.book_path);
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&snap.book_title);
    // 文件名带目标语言：用户拿到文件就知道是哪一版，不必打开猜
    let mut dest = dir.join(format!("{stem}（双语·{}）.epub", snap.config.target));
    for n in 1..1000 {
        if !dest.exists() {
            break;
        }
        dest = dir.join(format!("{stem}（双语·{}）({n}).epub", snap.config.target));
    }
    if dest.exists() {
        return Err(AppError::Other("这个目录里同名文件太多，换个文件夹".into()));
    }

    let report = crate::epub_export::export_bilingual(
        source,
        &dest,
        &snap.batches,
        &snap.xml_lang,
    )?;
    Ok(BilingualExportReport {
        path: dest.to_string_lossy().into_owned(),
        target_lang: snap.config.target,
        xml_lang: snap.xml_lang,
        chapters: report.chapters,
        blocks: report.blocks,
        skipped: report.skipped,
        job_count: snap.job_ids.len(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        warnings: report.warnings,
    })
}

/// 把这本书里与这条任务**同配置**的已译批次汇成一本双语 EPUB。
/// 参数是 job_id 而不是 book_id：用户从某条任务卡片点导出，但期望拿到整本书。
///
/// 与 `translate_texts` 同理：ZIP 解包、XHTML 改写、重新打包是秒级 IO，
/// 不能占住主线程。
#[tauri::command]
pub async fn export_bilingual_epub(
    state: State<'_, AppState>,
    job_id: String,
    dir: String,
) -> Result<BilingualExportReport> {
    let target = std::path::PathBuf::from(dir);
    if !target.is_dir() {
        return Err(AppError::Other("目标目录不存在".into()));
    }
    let db = std::sync::Arc::clone(&state.db);

    tauri::async_runtime::spawn_blocking(move || export_with_db(&db, &job_id, &target))
        .await
        .map_err(|e| AppError::Other(format!("导出线程异常：{e}")))?
}

/// Key 的存放状态。前端只拿到「配没配」和「存在哪种后端」，永远拿不到 Key 本身。
#[derive(serde::Serialize)]
pub struct SecretState {
    pub configured: bool,
    /// `dpapi`（Windows，密文与账户绑定）或 `private-file`（应用私有目录 + 0600）
    pub backend: String,
}

fn secret_state_of(state: &AppState) -> SecretState {
    SecretState {
        configured: crate::secrets::configured(&state.data_dir),
        backend: crate::secrets::backend().to_string(),
    }
}

#[tauri::command]
pub fn secret_set(state: State<'_, AppState>, value: String) -> Result<SecretState> {
    crate::secrets::set(&state.data_dir, &value)?;
    // 回读一次：写失败或解密不可用时，设置页会立刻显示「未保存」，而不是假装成功
    Ok(secret_state_of(&state))
}

#[tauri::command]
pub fn secret_state(state: State<'_, AppState>) -> Result<SecretState> {
    Ok(secret_state_of(&state))
}

#[tauri::command]
pub fn secret_clear(state: State<'_, AppState>) -> Result<SecretState> {
    crate::secrets::clear(&state.data_dir)?;
    Ok(secret_state_of(&state))
}

#[tauri::command]
pub fn ocr_clear(state: State<'_, AppState>, id: String) -> Result<()> {
    visible_book(&state, &id)?;
    let conn = state.db.lock().map_err(|_| AppError::Other("数据库忙".into()))?;
    crate::ocr::clear_book(&conn, &id)?;
    Ok(())
}

#[cfg(test)]
mod cover_rebuild_tests {
    use super::*;
    use crate::models::{Book, BookFormat, BookType, CoverState};
    use std::sync::{Arc, Mutex};

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("reader-test-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_book(id: &str, format: BookFormat, path: &str) -> Book {
        Book {
            id: id.to_string(),
            book_type: if format == BookFormat::Folder {
                BookType::Comic
            } else {
                BookType::Novel
            },
            format,
            path: path.to_string(),
            size: 1,
            mtime: 0,
            title: "测试".into(),
            author: None,
            // 模拟「曾经有封面，但文件被清理掉了」
            cover_path: Some("/nonexistent/old.jpg".into()),
            cover_state: CoverState::Ready,
            meta_locked: false,
            status: crate::models::BookStatus::Ok,
            private: false,
            missing: false,
            progress: None,
            metadata: None,
            added_at: 0,
            last_read_at: None,
        }
    }

    /// 图片文件夹：清空 covers 后重建应当重新产出缩略图并回写路径
    #[test]
    fn rebuild_restores_missing_cover() {
        let root = temp_dir("rebuild-cover");
        let book_dir = root.join("album");
        std::fs::create_dir_all(&book_dir).unwrap();

        // 一张 40x60 的纯色图，足够走完解码 → 缩略 → 写 jpg
        let img = image::RgbImage::from_pixel(40, 60, image::Rgb([120, 60, 200]));
        img.save(book_dir.join("001.png")).unwrap();

        let covers = root.join("covers");
        std::fs::create_dir_all(&covers).unwrap();

        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        db::init(&db.lock().unwrap()).unwrap();
        db::upsert_book(
            &db.lock().unwrap(),
            &sample_book("abc", BookFormat::Folder, &book_dir.to_string_lossy()),
        )
        .unwrap();

        // 重建前：路径指向的文件不存在
        assert!(!Path::new("/nonexistent/old.jpg").exists());

        let report = rebuild_all(&db, &covers).unwrap();
        assert_eq!(report.rebuilt, 1, "应当产出一张封面");
        assert_eq!(report.failed, 0);

        let out = covers.join("abc.jpg");
        assert!(out.is_file(), "缩略图应写入 covers 目录");
        assert!(std::fs::metadata(&out).unwrap().len() > 0);

        let book = db::get_book(&db.lock().unwrap(), "abc").unwrap().unwrap();
        assert_eq!(book.cover_state, CoverState::Ready);
        assert_eq!(
            book.cover_path.as_deref(),
            Some(out.to_string_lossy().as_ref())
        );
    }

    /// 重建封面时数据库锁必须放开：解包 + 解码是最贵的一段，
    /// 攥着锁就会把书架、进度、标注一起拖住。
    #[test]
    fn rebuild_releases_db_lock_while_decoding() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let root = temp_dir("rebuild-lock-scope");
        let book_dir = root.join("album");
        std::fs::create_dir_all(&book_dir).unwrap();
        for (i, color) in [[200u8, 30, 30], [30, 200, 30], [30, 30, 200]].iter().enumerate() {
            let img = image::RgbImage::from_pixel(40, 60, image::Rgb(*color));
            img.save(book_dir.join(format!("00{i}.png"))).unwrap();
        }

        let covers = root.join("covers");
        std::fs::create_dir_all(&covers).unwrap();

        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        db::init(&db.lock().unwrap()).unwrap();
        db::upsert_book(
            &db.lock().unwrap(),
            &sample_book("lock1", BookFormat::Folder, &book_dir.to_string_lossy()),
        )
        .unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let free = Arc::new(AtomicUsize::new(0));
        let hook_db = Arc::clone(&db);
        let hook_calls = Arc::clone(&calls);
        let hook_free = Arc::clone(&free);
        crate::cover::set_before_generate_hook(move || {
            hook_calls.fetch_add(1, Ordering::SeqCst);
            if hook_db.try_lock().is_ok() {
                hook_free.fetch_add(1, Ordering::SeqCst);
            }
        });

        let report = rebuild_all(&db, &covers).unwrap();
        crate::cover::clear_before_generate_hook();

        assert_eq!(report.rebuilt, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            free.load(Ordering::SeqCst),
            1,
            "生成封面时数据库锁没放开，重建期间 UI 会跟着卡住"
        );
    }

    /// 手动编辑书名后应当置位 meta_locked，且作者允许清空
    #[test]
    fn manual_meta_sets_lock_and_clears_author() {
        let root = temp_dir("manual-meta");
        let file = root.join("old-name.txt");
        std::fs::write(&file, b"hello").unwrap();

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        db::init(&conn).unwrap();
        db::upsert_book(
            &conn,
            &sample_book("m1", BookFormat::Txt, &file.to_string_lossy()),
        )
        .unwrap();

        db::set_meta(&conn, "m1", "新书名", Some("作者甲")).unwrap();
        let book = db::get_book(&conn, "m1").unwrap().unwrap();
        assert_eq!(book.title, "新书名");
        assert_eq!(book.author.as_deref(), Some("作者甲"));
        assert!(book.meta_locked, "手动改过就应锁住，避免扫描覆盖");

        // 作者可以清空（传 None 写入 NULL）
        db::set_meta(&conn, "m1", "新书名", None).unwrap();
        let book = db::get_book(&conn, "m1").unwrap().unwrap();
        assert!(book.author.is_none());
    }

    /// TXT 没有可取的首图，重建后应为占位而不是留着失效路径
    #[test]
    fn rebuild_clears_stale_path_for_txt() {
        let root = temp_dir("rebuild-txt");
        let file = root.join("novel.txt");
        std::fs::write(&file, b"hello").unwrap();

        let covers = root.join("covers");
        std::fs::create_dir_all(&covers).unwrap();

        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        db::init(&db.lock().unwrap()).unwrap();
        db::upsert_book(
            &db.lock().unwrap(),
            &sample_book("txt1", BookFormat::Txt, &file.to_string_lossy()),
        )
        .unwrap();

        let report = rebuild_all(&db, &covers).unwrap();
        assert_eq!(report.placeholder, 1);
        assert_eq!(report.rebuilt, 0);

        let book = db::get_book(&db.lock().unwrap(), "txt1").unwrap().unwrap();
        assert_eq!(book.cover_state, CoverState::Placeholder);
        // 关键：不能留着指向已删文件的路径，否则前端仍是裂图
        assert!(book.cover_path.is_none());
    }
}

#[cfg(test)]
mod bilingual_export_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier, Mutex};
    use std::time::{Duration, Instant};

    fn fixture() -> (Arc<Mutex<rusqlite::Connection>>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("cenro-export-cmd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let conn = crate::db::open(&dir.join("test.db")).unwrap();
        crate::db::init(&conn).unwrap();
        conn.execute(
            "INSERT INTO books (id, type, format, path, size, mtime, title, added_at)
             VALUES ('b1', 'novel', 'epub', '/tmp/b1.epub', 1, 0, '书', 0)",
            [],
        )
        .unwrap();
        (Arc::new(Mutex::new(conn)), dir)
    }

    fn add_job(
        conn: &rusqlite::Connection,
        id: &str,
        created: i64,
        target: &str,
        kind: &str,
        mode: &str,
        version: i64,
    ) {
        let config = serde_json::json!({
            "endpoint": "http://127.0.0.1:5001/v1/chat/completions",
            "model": "model-a",
            "target": target,
            "kind": kind,
            "mode": mode,
        })
        .to_string();
        conn.execute(
            "INSERT INTO translation_jobs
               (id, book_id, task_type, status, scope_key, config_hash, config_json,
                prompt_version, total_batches, created_at, updated_at)
             VALUES (?1, 'b1', 'epub', 'completed', 'all', ?2, ?3, ?4, 1, ?5, ?5)",
            rusqlite::params![id, format!("hash-{id}"), config, version, created],
        )
        .unwrap();
    }

    #[test]
    fn export_keeps_only_the_clicked_jobs_config_group() {
        let (db, _dir) = fixture();
        let conn = db.lock().unwrap();
        add_job(&conn, "base", 1, "简体中文", "prose", "fluent", 2);
        add_job(&conn, "other-lang", 2, "English", "prose", "fluent", 2);
        add_job(&conn, "other-kind", 3, "简体中文", "bubble", "fluent", 2);
        add_job(&conn, "other-mode", 4, "简体中文", "prose", "literal", 2);
        add_job(&conn, "old-prompt", 5, "简体中文", "prose", "fluent", 1);
        add_job(&conn, "same-later", 6, "简体中文", "prose", "fluent", 2);

        let base = crate::jobs::export_config_of(&conn, "base").unwrap();
        assert_eq!(base.target, "简体中文");
        let ids = crate::jobs::export_job_ids(&conn, "b1", &base).unwrap();
        assert_eq!(ids, vec!["base", "same-later"]);

        let english = crate::jobs::export_config_of(&conn, "other-lang").unwrap();
        assert_eq!(
            crate::jobs::export_job_ids(&conn, "b1", &english).unwrap(),
            vec!["other-lang"]
        );
    }

    #[test]
    fn database_lock_is_free_during_file_io() {
        let (db, dir) = fixture();
        let src = dir.join("b1.epub");
        std::fs::write(&src, b"not a real epub").unwrap();
        {
            let conn = db.lock().unwrap();
            conn.execute(
                "UPDATE books SET path = ?1 WHERE id = 'b1'",
                [src.to_string_lossy().as_ref()],
            )
            .unwrap();
            add_job(&conn, "j1", 1, "简体中文", "prose", "fluent", 2);
            // 必须有一条已完成批次，否则 snapshot 阶段就返回，钩子永远不触发
            conn.execute(
                "INSERT INTO translation_job_batches
                   (job_id, seq, status, chapter_ref, block_index, source_hash,
                    source_text, translated_text, updated_at)
                 VALUES ('j1', 0, 'completed', 'href:OEBPS/text/c1.xhtml', 0, 'h', ?1, ?2, 0)",
                rusqlite::params!["[\"第一章\"]", "[\"One\"]"],
            )
            .unwrap();
        }

        let barrier = Arc::new(Barrier::new(2));
        let hook_barrier = Arc::clone(&barrier);
        crate::epub_export::set_before_io_hook(move || {
            hook_barrier.wait();
            std::thread::sleep(Duration::from_millis(200));
        });

        let check_db = Arc::clone(&db);
        let got = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&got);
        let checker = std::thread::spawn(move || {
            barrier.wait();
            let start = Instant::now();
            let _guard = check_db.lock().unwrap();
            flag.store(start.elapsed() < Duration::from_millis(100), Ordering::SeqCst);
        });

        // 假 EPUB 会在 hook 之后解析失败；这里只关心锁的行为
        let _ = export_with_db(&db, "j1", &dir);
        checker.join().unwrap();
        crate::epub_export::clear_before_io_hook();

        assert!(
            got.load(Ordering::SeqCst),
            "ZIP 处理期间数据库锁没放开"
        );
    }

    #[test]
    fn report_identifies_the_exported_language() {
        let (db, dir) = fixture();
        let src = dir.join("b1.epub");
        crate::epub_export::tests::build_epub(&src);
        {
            let conn = db.lock().unwrap();
            conn.execute(
                "UPDATE books SET path = ?1 WHERE id = 'b1'",
                [src.to_string_lossy().as_ref()],
            )
            .unwrap();
            add_job(&conn, "j1", 1, "English", "prose", "fluent", 2);
            conn.execute(
                "INSERT INTO translation_job_batches
                   (job_id, seq, status, chapter_ref, block_index, source_hash,
                    source_text, translated_text, updated_at)
                 VALUES ('j1', 0, 'completed', 'href:OEBPS/text/c1.xhtml', 0, 'h', ?1, ?2, 0)",
                rusqlite::params![
                    serde_json::to_string(&["第一章", "雪停了。", "灯亮起来。"]).unwrap(),
                    serde_json::to_string(&["Chapter One", "Snow stopped.", "Lights on."]).unwrap(),
                ],
            )
            .unwrap();
        }

        let report = export_with_db(&db, "j1", &dir).unwrap();
        assert_eq!(report.target_lang, "English");
        assert_eq!(report.xml_lang, "en");
        assert_eq!(report.job_count, 1);
        assert_eq!(report.blocks, 3);
        // 性能记录点：三章小样的端到端耗时与产物大小
        println!(
            "PERF bilingual export: {} bytes, {} ms",
            std::fs::metadata(&report.path).unwrap().len(),
            report.elapsed_ms
        );
        assert!(report.path.contains("English"));
        assert!(std::path::Path::new(&report.path).is_file());

        let mut archive = zip::ZipArchive::new(std::fs::File::open(&report.path).unwrap()).unwrap();
        let mut xhtml = String::new();
        use std::io::Read;
        archive
            .by_name("OEBPS/text/c1.xhtml")
            .unwrap()
            .read_to_string(&mut xhtml)
            .unwrap();
        assert!(xhtml.contains("xml:lang=\"en\""));
        assert!(!xhtml.contains("xml:lang=\"zh\""));
    }
}

#[cfg(test)]
mod backup_export_lock_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// 导出备份时数据库锁必须放开：拷库只要几毫秒，压缩与读封面才是大头。
    /// 之前整趟导出都在锁里，备份期间书架、进度、标注全部排队。
    #[test]
    fn backup_export_releases_db_lock_while_zipping() {
        let dir =
            std::env::temp_dir().join(format!("cenro-backup-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let covers = dir.join("covers");
        std::fs::create_dir_all(&covers).unwrap();

        let conn = db::open(&dir.join("test.db")).unwrap();
        db::init(&conn).unwrap();
        conn.execute(
            "INSERT INTO books (id, type, format, path, size, mtime, title, added_at)
             VALUES ('b1', 'comic', 'cbz', '/tmp/b1.cbz', 1, 0, '书', 0)",
            [],
        )
        .unwrap();
        std::fs::write(covers.join("b1.jpg"), b"fake-jpeg").unwrap();

        let db = Arc::new(Mutex::new(conn));

        let calls = Arc::new(AtomicUsize::new(0));
        let free = Arc::new(AtomicUsize::new(0));
        let hook_db = Arc::clone(&db);
        let hook_calls = Arc::clone(&calls);
        let hook_free = Arc::clone(&free);
        crate::backup::set_before_io_hook(move || {
            hook_calls.fetch_add(1, Ordering::SeqCst);
            if hook_db.try_lock().is_ok() {
                hook_free.fetch_add(1, Ordering::SeqCst);
            }
        });

        let target = dir.join("out.zip");
        let report = export_backup_with_db(&db, &covers, &target, true, false).unwrap();
        crate::backup::clear_before_io_hook();

        assert_eq!(report.books, 1);
        assert_eq!(report.covers, 1);
        assert!(target.is_file(), "备份包应当落盘");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            free.load(Ordering::SeqCst),
            1,
            "打包期间数据库锁没放开，导出备份会把整个界面拖住"
        );
    }
}

#[cfg(test)]
mod text_cache_privacy_tests {
    use super::*;
    use crate::privacy::PrivacyConfig;
    use std::sync::{Arc, Mutex};

    const BODY: &str = "第一章 秘密正文，锁定后不该还能读到。";

    fn fixture() -> (AppState, String, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "cenro-txt-cache-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let conn = db::open(&dir.join("test.db")).unwrap();
        db::init(&conn).unwrap();
        let id = "private-book".to_string();
        conn.execute(
            "INSERT INTO books (id, type, format, path, size, mtime, title, private, added_at)
             VALUES (?1, 'novel', 'txt', ?2, ?3, 0, '秘密', 1, 0)",
            rusqlite::params![
                id,
                dir.join("secret.txt").to_string_lossy().as_ref(),
                BODY.len() as i64
            ],
        )
        .unwrap();

        let state = AppState {
            db: Arc::new(Mutex::new(conn)),
            cover_dir: dir.join("covers"),
            text_cache: Mutex::new(None),
            html_cache: Mutex::new(None),
            comic_cache: dir.join("comic"),
            epub_cache: dir.join("epub"),
            data_dir: dir.clone(),
            backup_dir: dir.join("backups"),
            startup_book: Mutex::new(None),
            ocr: crate::ocr::Ocr::new(),
            privacy: Mutex::new(crate::privacy::Session::default()),
            privacy_config: Mutex::new(PrivacyConfig {
                enabled: true,
                pin_hash: "test".into(),
                lock_after_minutes: 0,
            }),
            jobs: Arc::new(crate::jobs::JobRuntime::new()),
        };
        (state, "private-book".into(), dir)
    }

    /// 隐私书正文进缓存后锁定：再读必须拒绝，不能因为命中缓存就跳过鉴权。
    #[test]
    fn locked_private_book_cannot_read_cached_text() {
        let (state, id, _dir) = fixture();
        state.privacy.lock().unwrap().unlock();
        *state.text_cache.lock().unwrap() = Some(crate::CachedText {
            book_id: id.clone(),
            text: BODY.into(),
        });

        assert_eq!(read_text_range_inner(&state, &id, 0, BODY.len()).unwrap(), BODY);

        state.privacy.lock().unwrap().lock();
        let err = read_text_range_inner(&state, &id, 0, BODY.len()).unwrap_err();
        assert!(
            err.to_string().contains("不存在"),
            "锁定后必须当书不存在，不能返回缓存正文：{err}"
        );
    }

    /// 缓存里是隐私书正文，锁定后连别的 id 也不能借它返回内容。
    #[test]
    fn locked_cache_cannot_be_read_through_another_id() {
        let (state, id, _dir) = fixture();
        state.privacy.lock().unwrap().unlock();
        *state.text_cache.lock().unwrap() = Some(crate::CachedText {
            book_id: id.clone(),
            text: BODY.into(),
        });
        state.privacy.lock().unwrap().lock();

        assert!(read_text_range_inner(&state, &id, 0, 3).is_err());
        assert!(
            read_text_range_inner(&state, "some-other-id", 0, 3).is_err(),
            "别的 id 也不该读到缓存里的隐私正文"
        );
    }
}

#[cfg(test)]
mod book_delete_ocr_tests {
    use super::*;

    fn fixture() -> (rusqlite::Connection, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("cenro-del-ocr-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let conn = db::open(&dir.join("test.db")).unwrap();
        db::init(&conn).unwrap();
        conn.execute(
            "INSERT INTO books (id, type, format, path, size, mtime, title, added_at)
             VALUES ('b1', 'pdf', 'pdf', ?1, 1, 0, '扫描件', 0)",
            [dir.join("scan.pdf").to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ocr_pages (book_id, page, text, chars, engine, created_at)
             VALUES ('b1', 0, '这是一页识别出来的正文', 11, 'test', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ocr_jobs (book_id, total, done, status, engine, updated_at)
             VALUES ('b1', 10, 10, 'done', 'test', 0)",
            [],
        )
        .unwrap();
        (conn, dir)
    }

    #[test]
    fn deleting_book_clears_ocr_data() {
        let (conn, _dir) = fixture();
        purge_book_record(&conn, "b1").unwrap();

        let pages: i64 = conn
            .query_row("SELECT COUNT(*) FROM ocr_pages WHERE book_id = 'b1'", [], |r| r.get(0))
            .unwrap();
        let jobs: i64 = conn
            .query_row("SELECT COUNT(*) FROM ocr_jobs WHERE book_id = 'b1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pages, 0, "删书后 OCR 页文本必须清掉");
        assert_eq!(jobs, 0, "删书后 OCR 任务必须清掉");
    }

    /// 重新导入同一路径后不该读到上一版的 OCR 文本。
    #[test]
    fn reimport_does_not_inherit_old_ocr() {
        let (conn, dir) = fixture();
        purge_book_record(&conn, "b1").unwrap();
        conn.execute(
            "INSERT INTO books (id, type, format, path, size, mtime, title, added_at)
             VALUES ('b1', 'pdf', 'pdf', ?1, 1, 0, '扫描件', 0)",
            [dir.join("scan.pdf").to_string_lossy().as_ref()],
        )
        .unwrap();

        let text: Option<String> = conn
            .query_row("SELECT text FROM ocr_pages WHERE book_id = 'b1' AND page = 0", [], |r| r.get(0))
            .ok();
        let found = text
            .as_deref()
            .and_then(|t| crate::ocr::find_in_page(t, "识别出来", 20))
            .is_some();
        assert!(!found, "重新导入后不该命中旧书的 OCR 文本");
    }
}

#[cfg(test)]
mod restore_runtime_tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn restore_is_rejected_while_a_job_holds_a_lease() {
        let runtime = crate::jobs::JobRuntime::new();
        runtime.lifecycle.lock().insert("j1".into(), Instant::now());

        let err = restore_runtime_begin(&runtime).unwrap_err();
        assert!(err.to_string().contains("正在运行"), "{err}");
    }

    /// 恢复后备份里 running 的任务必须回到 queued，旧控制块要清掉，
    /// 否则面板显示「翻译中」，但 worker 不会再领它。
    #[test]
    fn restore_requeues_jobs_and_clears_old_controls() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        db::init(&conn).unwrap();
        conn.execute(
            "INSERT INTO books (id, type, format, path, size, mtime, title, added_at)
             VALUES ('b1', 'novel', 'txt', '/tmp/b1.txt', 1, 0, '书', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO translation_jobs
               (id, book_id, task_type, status, scope_key, config_hash, config_json,
                prompt_version, total_batches, created_at, updated_at)
             VALUES ('j1', 'b1', 'novel', 'running', 'all', 'h', '{}', 2, 1, 0, 0)",
            [],
        )
        .unwrap();

        let runtime = crate::jobs::JobRuntime::new();
        runtime.install_control("j1", Arc::new(crate::jobs::JobControl::new()));

        {
            let guard = restore_runtime_begin(&runtime).unwrap();
            restore_runtime_finish(&conn, &runtime).unwrap();
            drop(guard);
        }

        let status: String = conn
            .query_row("SELECT status FROM translation_jobs WHERE id = 'j1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "queued", "恢复后的 running 任务必须能被重新领取");
        assert!(runtime.control_of("j1").is_none(), "旧会话的暂停/取消旗子要清掉");
    }
}
