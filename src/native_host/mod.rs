//! 브라우저 없이 문서와 렌더러의 수명을 유지하는 opt-in host 계층.
//!
//! 문서 엔진의 편집 정책은 바꾸지 않는다. 세션은 생성한 스레드에서 사용하며
//! 페이지 좌표는 기존 layer tree의 96-DPI 논리 좌표를 그대로 사용한다.

pub mod accessibility;
pub mod clipboard;
pub mod commands;
pub mod editor;
pub mod fonts;
#[cfg(all(feature = "native-skia-d3d", target_os = "windows"))]
pub mod gpu_d3d;
#[cfg(all(feature = "native-skia-gl", target_os = "linux"))]
pub mod gpu_gl;
#[cfg(all(feature = "native-skia-metal", target_os = "macos"))]
pub mod gpu_metal;
pub mod presentation;
#[cfg(feature = "native-skia")]
pub mod region_cache;
pub mod render_snapshot;
pub mod runtime;
pub mod save;
pub mod view;

use std::marker::PhantomData;
use std::rc::Rc;

use serde::Serialize;

use crate::{DocumentCore, HwpError};

pub const MAX_DOCUMENT_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_FRAME_PIXELS: u64 = 16 * 1024 * 1024;
pub const MAX_RENDER_CACHE_ENTRIES: usize = 64;
pub const MAX_RENDER_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub enum NativeHostError {
    InvalidArgument(String),
    LimitExceeded(String),
    Unsupported(String),
    FeatureDisabled,
    StaleRevision { expected: u64, actual: u64 },
    Core(HwpError),
}

impl From<crate::document_core::native_interaction::NativeInteractionError> for NativeHostError {
    fn from(error: crate::document_core::native_interaction::NativeInteractionError) -> Self {
        use crate::document_core::native_interaction::NativeInteractionError;
        match error {
            NativeInteractionError::InvalidInput(message) => Self::InvalidArgument(message.into()),
            NativeInteractionError::InvalidPosition(message) => Self::InvalidArgument(message),
            NativeInteractionError::Unsupported(message) => Self::Unsupported(message.into()),
            NativeInteractionError::InvalidCoreResult(message) => {
                Self::Core(HwpError::RenderError(message))
            }
            NativeInteractionError::Core(error) => Self::Core(error),
        }
    }
}

impl From<HwpError> for NativeHostError {
    fn from(error: HwpError) -> Self {
        match error {
            HwpError::ResourceLimit(message) => Self::LimitExceeded(message),
            other => Self::Core(other),
        }
    }
}

impl std::fmt::Display for NativeHostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidArgument(message)
            | Self::LimitExceeded(message)
            | Self::Unsupported(message) => f.write_str(message),
            Self::FeatureDisabled => f.write_str("native-skia feature is required"),
            Self::StaleRevision { expected, actual } => {
                write!(f, "expected revision {expected}, current revision {actual}")
            }
            Self::Core(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for NativeHostError {}

impl NativeHostError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidArgument(_) => "invalidArgument",
            Self::LimitExceeded(_) => "limitExceeded",
            Self::Unsupported(_) => "unsupported",
            Self::FeatureDisabled => "featureDisabled",
            Self::StaleRevision { .. } => "staleRevision",
            Self::Core(_) => "documentError",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeObjectParagraph {
    pub paragraph: u32,
    /// At least one of its objects is a table.
    pub table: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativePageSize {
    pub width: f64,
    pub height: f64,
}

/// RGBA8 premultiplied, sRGB, 위에서 아래로 저장한 프레임.
/// `pixels.stride`를 사용하며 픽셀은 세션보다 오래 소유할 수 있다.
pub struct NativeFrame {
    pub pixels: crate::renderer::raster_pixels::RasterPixels,
    pub revision: u64,
    pub font_generation: u64,
    /// 확대된 전체 페이지 픽셀 격자에서 이 버퍼의 왼쪽 위 원점.
    pub origin_x: i32,
    pub origin_y: i32,
}

pub struct NativeDocumentSession {
    pub(super) core: DocumentCore,
    revision: u64,
    font_generation: u64,
    fonts: fonts::NativeFontState,
    // Explicit immutable inputs, independent of the renderer's native copies.
    // Snapshots share these bytes without reopening the caller's font paths.
    font_data: std::sync::Arc<[Vec<u8>]>,
    saved_revision: Option<u64>,
    pending_save: Option<save::PendingSaveCheckpoint>,
    #[cfg(feature = "native-skia")]
    renderer: std::cell::OnceCell<crate::renderer::skia::SkiaLayerRenderer>,
    #[cfg(feature = "native-skia")]
    region_cache: std::cell::RefCell<region_cache::NativeRegionCache>,
    // feature가 꺼진 빌드도 같은 스레드 소유권 계약을 지킨다.
    _thread_affinity: PhantomData<Rc<()>>,
}

impl NativeDocumentSession {
    pub fn from_core(core: DocumentCore) -> Self {
        let fonts = fonts::NativeFontState::from_environment(core.font_environment().cloned());
        #[cfg(feature = "native-skia")]
        let (core, renderer) = {
            let mut core = core;
            let renderer = crate::renderer::skia::SkiaLayerRenderer::new()
                .with_cache_limits(MAX_RENDER_CACHE_ENTRIES, MAX_RENDER_CACHE_BYTES);
            // 공급을 확인하지 못하면 원본 HFT 메트릭을 유지한다.
            let _ = renderer.prepare_native_otf_fonts(&mut core);
            (core, std::cell::OnceCell::from(renderer))
        };
        Self {
            core,
            revision: 0,
            font_generation: 0,
            fonts,
            font_data: std::sync::Arc::from(Vec::<Vec<u8>>::new()),
            saved_revision: None,
            pending_save: None,
            #[cfg(feature = "native-skia")]
            renderer,
            #[cfg(feature = "native-skia")]
            region_cache: std::cell::RefCell::new(region_cache::NativeRegionCache::default()),
            _thread_affinity: PhantomData,
        }
    }

    pub fn new_blank() -> Result<Self, NativeHostError> {
        let mut core = DocumentCore::new_empty();
        core.create_blank_document_native()?;
        Ok(Self::from_core(core))
    }

    /// 빈 문서에 HTML 을 붙여 연다. 표·그림도 가져온다 — 편집기의 `paste_html` 은
    /// undo 스냅샷이 본문 글자만 다뤄 표·개체 HTML 을 거부하지만, 여는 시점에는 이력이 없다.
    /// The section's paper definition as JSON (`width`, `height`, `marginLeft` ...,
    /// in HWPUNIT).
    pub fn page_def(&self, section: u32) -> Result<String, NativeHostError> {
        Ok(self.core.get_page_def_native(section as usize)?)
    }

    /// Change the section's paper definition and repaginate. This is not an
    /// editor action: it records no undo entry. A host can narrow the paper for
    /// a small screen and restore the original before saving.
    pub fn set_page_def(&mut self, section: u32, json: &str) -> Result<u64, NativeHostError> {
        self.core.set_page_def_native(section as usize, json)?;
        self.did_mutate()
    }

    /// Body paragraphs of one section that hold object controls (tables,
    /// pictures, shapes, fields ...). Scalar text edits reject these paragraphs,
    /// so a host uses this to offer object actions instead of a text caret.
    pub fn object_paragraphs(
        &self,
        section: u32,
    ) -> Result<Vec<NativeObjectParagraph>, NativeHostError> {
        use crate::model::control::Control;
        let section = self
            .core
            .document()
            .sections
            .get(section as usize)
            .ok_or_else(|| NativeHostError::InvalidArgument("section out of range".into()))?;
        Ok(section
            .paragraphs
            .iter()
            .enumerate()
            .filter_map(|(index, paragraph)| {
                let mut objects = paragraph
                    .controls
                    .iter()
                    .filter(|control| {
                        !matches!(control, Control::SectionDef(_) | Control::ColumnDef(_))
                    })
                    .peekable();
                objects.peek()?;
                Some(NativeObjectParagraph {
                    paragraph: index as u32,
                    table: objects.any(|control| matches!(control, Control::Table(_))),
                })
            })
            .collect())
    }

    pub fn new_from_html(html: &str) -> Result<Self, NativeHostError> {
        let mut core = DocumentCore::new_empty();
        core.create_blank_document_native()?;
        import_document_html(&mut core, html)?;
        Ok(Self::from_core(core))
    }

    /// 빈 문서에 HTML 을 가져온다(`new_from_html` 과 같은 가져오기). 그 전에 쪽 설정을
    /// 바꿀 수 있다는 점만 다르다 — 폭을 적지 않은 표는 붙이는 순간의 본문 폭을 받고 쪽
    /// 설정을 나중에 바꿔도 표 폭은 그대로이므로, 가로 용지 문서는 용지를 먼저 정하고
    /// 가져와야 한다. 내용이 있는 문서는 거부한다.
    pub fn import_html(&mut self, html: &str) -> Result<u64, NativeHostError> {
        if !is_blank_document(self.core.document()) {
            return Err(NativeHostError::InvalidArgument(
                "importHtml needs a blank document".into(),
            ));
        }
        import_document_html(&mut self.core, html)?;
        // from_core 와 같다: 가져온 글꼴 이름을 공급 글꼴에 맞추고, 못 맞추면 원본 메트릭을 쓴다.
        #[cfg(feature = "native-skia")]
        if let Some(renderer) = self.renderer.get() {
            let _ = renderer.prepare_native_otf_fonts(&mut self.core);
        }
        self.did_mutate()
    }

    pub fn open_bytes(bytes: &[u8], password: Option<&[u8]>) -> Result<Self, NativeHostError> {
        if bytes.is_empty() {
            return Err(NativeHostError::InvalidArgument("empty document".into()));
        }
        if bytes.len() > MAX_DOCUMENT_BYTES || password.is_some_and(|p| p.len() > 4096) {
            return Err(NativeHostError::LimitExceeded(
                "document or password exceeds limit".into(),
            ));
        }
        let mut core = DocumentCore::new_empty();
        core.load_bytes(bytes, password)?;
        let mut session = Self::from_core(core);
        session.saved_revision = Some(0);
        Ok(session)
    }

    /// Open an explicitly chosen recovery payload as an unsaved document.
    /// The recovery artifact is not a user save checkpoint or a source path.
    pub fn open_recovery_bytes(bytes: &[u8]) -> Result<Self, NativeHostError> {
        let mut session = Self::open_bytes(bytes, None)?;
        session.saved_revision = None;
        Ok(session)
    }

    pub fn document(&self) -> &DocumentCore {
        &self.core
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn font_generation(&self) -> u64 {
        self.font_generation
    }

    pub fn is_frame_current(&self, revision: u64, font_generation: u64) -> bool {
        self.revision == revision && self.font_generation == font_generation
    }

    pub fn clear_caches(&self) {
        #[cfg(feature = "native-skia")]
        self.region_cache.borrow_mut().invalidate();
        #[cfg(feature = "native-skia")]
        if let Some(renderer) = self.renderer.get() {
            renderer.clear_caches();
        }
    }

    #[cfg(feature = "native-skia")]
    pub fn cache_stats(&self) -> crate::renderer::skia::NativeSkiaCacheStats {
        self.renderer
            .get()
            .map(|renderer| renderer.cache_stats())
            .unwrap_or_default()
    }

    pub(super) fn did_mutate(&mut self) -> Result<u64, NativeHostError> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| NativeHostError::LimitExceeded("document revision exhausted".into()))?;
        self.clear_caches();
        Ok(self.revision)
    }

    pub fn check_revision(&self, expected: u64) -> Result<(), NativeHostError> {
        if expected != self.revision {
            return Err(NativeHostError::StaleRevision {
                expected,
                actual: self.revision,
            });
        }
        Ok(())
    }

    pub fn page_size(&self, page: u32) -> Result<NativePageSize, NativeHostError> {
        self.check_page(page)?;
        let tree = self
            .core
            .build_page_layer_tree_with_profile(page, crate::paint::RenderProfile::Screen)?;
        Ok(NativePageSize {
            width: tree.page_width,
            height: tree.page_height,
        })
    }

    fn check_page(&self, page: u32) -> Result<(), NativeHostError> {
        if page >= self.core.page_count() {
            return Err(NativeHostError::InvalidArgument(
                "page index out of range".into(),
            ));
        }
        Ok(())
    }

    pub fn render_page(&self, page: u32, scale: f64) -> Result<NativeFrame, NativeHostError> {
        self.check_page(page)?;
        Self::check_scale(scale)?;
        #[cfg(feature = "native-skia")]
        {
            use crate::renderer::layer_renderer::RasterRenderOptions;
            let tree = self
                .core
                .build_page_layer_tree_with_profile(page, crate::paint::RenderProfile::Screen)?;
            let pixels = self.renderer().render_pixels_with_options(
                &tree,
                RasterRenderOptions {
                    scale,
                    max_pixels: MAX_FRAME_PIXELS,
                    transparent: false,
                    ..Default::default()
                },
            )?;
            Ok(NativeFrame {
                pixels,
                revision: self.revision,
                font_generation: self.font_generation,
                origin_x: 0,
                origin_y: 0,
            })
        }
        #[cfg(not(feature = "native-skia"))]
        Err(NativeHostError::FeatureDisabled)
    }

    pub fn render_region(
        &self,
        page: u32,
        region: crate::renderer::raster_pixels::RasterRegion,
        scale: f64,
    ) -> Result<NativeFrame, NativeHostError> {
        self.check_page(page)?;
        Self::check_scale(scale)?;
        #[cfg(feature = "native-skia")]
        {
            self.render_region_cached(page, region, scale)
        }
        #[cfg(not(feature = "native-skia"))]
        {
            let _ = region;
            Err(NativeHostError::FeatureDisabled)
        }
    }

    /// Opt-in fixed-grid rendering for large pages and high scales.
    /// The full-page exact-crop API remains available through `render_region`.
    pub fn render_tiled_region(
        &self,
        page: u32,
        region: crate::renderer::raster_pixels::RasterRegion,
        scale: f64,
    ) -> Result<NativeFrame, NativeHostError> {
        self.check_page(page)?;
        Self::check_scale(scale)?;
        #[cfg(feature = "native-skia")]
        {
            self.render_tiled_region_cached(page, region, scale)
        }
        #[cfg(not(feature = "native-skia"))]
        {
            let _ = region;
            Err(NativeHostError::FeatureDisabled)
        }
    }

    #[cfg(feature = "native-skia")]
    fn renderer(&self) -> &crate::renderer::skia::SkiaLayerRenderer {
        self.renderer.get_or_init(|| {
            crate::renderer::skia::SkiaLayerRenderer::new()
                .with_cache_limits(MAX_RENDER_CACHE_ENTRIES, MAX_RENDER_CACHE_BYTES)
        })
    }

    fn check_scale(scale: f64) -> Result<(), NativeHostError> {
        if !scale.is_finite() || scale <= 0.0 || scale > 64.0 {
            return Err(NativeHostError::InvalidArgument(
                "scale must be finite and in (0, 64]".into(),
            ));
        }
        Ok(())
    }
}

/// 빈 문서에 HTML 을 붙이고 최상위 표를 본문 흐름에 놓는다.
fn import_document_html(core: &mut DocumentCore, html: &str) -> Result<(), NativeHostError> {
    let result = core.paste_html_native(0, 0, 0, html)?;
    if !result.contains("\"ok\":true") {
        return Err(NativeHostError::InvalidArgument(
            "HTML could not be imported".into(),
        ));
    }
    flow_top_level_tables(core)
}

/// 구역 하나, 글자 없는 문단 하나, 구역·단 정의 말고는 개체가 없는 문서.
fn is_blank_document(document: &crate::model::document::Document) -> bool {
    use crate::model::control::Control;
    let [section] = document.sections.as_slice() else {
        return false;
    };
    let [paragraph] = section.paragraphs.as_slice() else {
        return false;
    };
    paragraph.text.is_empty()
        && paragraph
            .controls
            .iter()
            .all(|control| matches!(control, Control::SectionDef(_) | Control::ColumnDef(_)))
}

/// HTML 가져오기는 표를 글자처럼 취급하는 개체로 만든다. 붙여넣기에는 맞지만,
/// 문서 전체를 HTML로 열 때는 한 쪽보다 긴 표가 쪽 경계에서 나뉘지 못해 잘린다.
/// 새 문서의 최상위 표를 본문 흐름에 놓고 행 단위로 쪽을 나누게 한다.
fn flow_top_level_tables(core: &mut DocumentCore) -> Result<(), NativeHostError> {
    let inline_tables: Vec<(usize, usize, usize)> = core
        .document()
        .sections
        .iter()
        .enumerate()
        .flat_map(|(section, body)| {
            body.paragraphs
                .iter()
                .enumerate()
                .flat_map(move |(paragraph, host)| {
                    host.controls
                        .iter()
                        .enumerate()
                        .filter(|(_, control)| {
                            matches!(control, crate::model::control::Control::Table(table) if table.common.treat_as_char)
                        })
                        .map(move |(control, _)| (section, paragraph, control))
                })
        })
        .collect();
    for (section, paragraph, control) in inline_tables {
        core.set_table_properties_native(
            section,
            paragraph,
            control,
            r#"{"treatAsChar":false,"pageBreak":2}"#,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod html_table_flow_tests {
    use super::*;

    fn table_html(rows: usize) -> String {
        let body: String = (1..=rows)
            .map(|row| format!("<tr><td>row {row}</td><td>value</td></tr>"))
            .collect();
        format!(
            "<p>before</p><table border=\"1\"><thead><tr><th>name</th><th>value</th></tr></thead><tbody>{body}</tbody></table>"
        )
    }

    fn tables(session: &NativeDocumentSession) -> Vec<&crate::model::table::Table> {
        session
            .document()
            .document()
            .sections
            .iter()
            .flat_map(|section| section.paragraphs.iter())
            .flat_map(|paragraph| paragraph.controls.iter())
            .filter_map(|control| match control {
                crate::model::control::Control::Table(table) => Some(&**table),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn html_document_tables_flow_with_text_and_break_by_row() {
        let session = NativeDocumentSession::new_from_html(&table_html(3)).unwrap();
        let tables = tables(&session);
        assert_eq!(tables.len(), 1);
        assert!(!tables[0].common.treat_as_char);
        assert_eq!(
            tables[0].page_break,
            crate::model::table::TablePageBreak::RowBreak
        );
        assert!(tables[0].repeat_header);
    }

    /// 첫 행 칸 폭의 합(HWPUNIT).
    fn first_row_width(table: &crate::model::table::Table) -> u32 {
        table
            .cells
            .iter()
            .filter(|cell| cell.row == 0)
            .map(|cell| cell.width)
            .sum()
    }

    #[test]
    fn import_html_after_landscape_page_def_sizes_tables_to_the_landscape_body() {
        // A4, 좌우 20mm · 위아래 15mm, 가로
        let page = r#"{"width":59528,"height":84188,"marginLeft":5668,"marginRight":5668,"marginTop":4252,"marginBottom":4252,"marginHeader":0,"marginFooter":0,"landscape":true}"#;
        let mut landscape = NativeDocumentSession::new_blank().unwrap();
        landscape.set_page_def(0, page).unwrap();
        landscape.import_html(&table_html(3)).unwrap();

        let section = &landscape.document().document().sections[0];
        assert!(section.section_def.page_def.landscape);
        let wide = tables(&landscape);
        assert_eq!(wide.len(), 1);
        assert!(!wide[0].common.treat_as_char);
        // 가로 본문 폭(84188 - 2 × 5668)에서 표 바깥 여백(2 × 283)을 뺀 폭을 열이 나눠 갖는다.
        let body = 84188 - 2 * 5668 - 2 * 283;
        assert!(
            body - first_row_width(wide[0]) < 2,
            "{}",
            first_row_width(wide[0])
        );

        // 같은 HTML 을 세로 빈 문서 기본 설정으로 열면 표가 더 좁다.
        let portrait = NativeDocumentSession::new_from_html(&table_html(3)).unwrap();
        assert!(first_row_width(tables(&portrait)[0]) < first_row_width(wide[0]));
    }

    #[test]
    fn import_html_rejects_a_document_with_content() {
        let mut session = NativeDocumentSession::new_from_html("<p>text</p>").unwrap();
        assert!(session.import_html(&table_html(1)).is_err());
        let mut blank = NativeDocumentSession::new_blank().unwrap();
        blank.import_html("<p>text</p>").unwrap();
        assert!(blank.import_html("<p>again</p>").is_err());
    }

    #[test]
    fn table_taller_than_a_page_continues_on_the_next_page() {
        let short = NativeDocumentSession::new_from_html(&table_html(3)).unwrap();
        let long = NativeDocumentSession::new_from_html(&table_html(120)).unwrap();
        assert_eq!(short.document().page_count(), 1);
        assert!(long.document().page_count() >= 3);
    }
}
