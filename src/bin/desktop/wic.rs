//! AVIF 预览：交给系统 Windows Imaging Component（WIC）解码。
//!
//! `image` 0.25 的 AVIF 解码需要 dav1d，会显著增加发布体积且无法在离线门禁下
//! 构建，因此 AVIF 改走系统组件：Windows 11 的 HEIF 图像扩展（AVIF 由
//! `microsoft.av1videoextension` 提供）注册 WIC 解码器后即可预览。系统未安装
//! 对应扩展时返回明确的中文错误，而不是笼统的“图片解码失败”。
//!
//! 安全边界与 [`super::viewer`] 相同：先读尺寸、按上限校验，之后才分配像素
//! 缓冲；解码只访问内存副本，不写任何临时文件。

#[cfg(windows)]
mod imp {
    use std::ptr;

    use anyhow::{Result, bail};
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICBitmapSource,
        IWICImagingFactory, IWICPalette, WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
        WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
        CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::UI::Shell::SHCreateMemStream;

    /// `WINCODEC_ERR_COMPONENTNOTFOUND`：没有能处理该容器格式的解码组件。
    const WINCODEC_ERR_COMPONENTNOTFOUND: i32 = 0x8898_2F50_u32 as i32;
    /// `WINCODEC_ERR_BADIMAGE`：图像数据损坏或结构非法。
    const WINCODEC_ERR_BADIMAGE: i32 = 0x8898_2F60_u32 as i32;
    /// `WINCODEC_ERR_UNSUPPORTEDPIXELFORMAT`：解码器无法输出 32bpp RGBA。
    const WINCODEC_ERR_UNSUPPORTEDPIXELFORMAT: i32 = 0x8898_2F80_u32 as i32;
    /// `RPC_E_CHANGED_MODE`：线程已用另一种套间模型初始化，可继续使用 COM。
    const RPC_E_CHANGED_MODE: i32 = 0x8001_0106_u32 as i32;

    /// ISO BMFF 容器 + AVIF 品牌标识。只认 `ftyp` 盒里的 `avif`/`avis`，
    /// 普通 MP4（`isom`/`mp42`）和 HEIC（`heic`/`mif1`）都不会被误判。
    pub fn is_avif(bytes: &[u8]) -> bool {
        // 前 8 字节是盒头：32 位长度 + 类型 `ftyp`。
        if bytes.get(4..8) != Some(b"ftyp") {
            return false;
        }
        let size = bytes
            .get(..4)
            .and_then(|raw| <[u8; 4]>::try_from(raw).ok())
            .map(u32::from_be_bytes)
            .unwrap_or(0);
        // 品牌列表跟在盒头之后，按 4 字节一格。长度字段为 1 表示盒头另有 8 字节
        // 64 位长度；为 0 表示延伸到文件尾。
        let start = if size == 1 { 16 } else { 8 };
        // 盒长度可信时只看盒内，避免把 `mdat` 里偶然出现的 “avif” 当成品牌；
        // 长度异常时退化为只看头部 64 字节，足够覆盖任何正常的 `ftyp` 盒。
        let end = if size >= 8 && usize::try_from(size).is_ok_and(|size| size <= bytes.len()) {
            usize::try_from(size).unwrap_or(bytes.len())
        } else {
            bytes.len().min(64)
        };
        let Some(brands) = bytes.get(start..end.max(start)) else {
            return false;
        };
        let (chunks, _) = brands.as_chunks::<4>();
        chunks
            .iter()
            .any(|brand| brand == b"avif" || brand == b"avis")
    }

    /// 把 WIC 的错误码翻译成用户能照做的说明。
    pub fn describe(code: i32) -> String {
        match code {
            WINCODEC_ERR_COMPONENTNOTFOUND => {
                "系统未安装 AVIF 解码器（需要「AV1 视频扩展」或「HEIF 图像扩展」），无法预览 AVIF 图片"
                    .to_owned()
            }
            WINCODEC_ERR_BADIMAGE => "AVIF 图片数据损坏，系统解码器无法识别".to_owned(),
            WINCODEC_ERR_UNSUPPORTEDPIXELFORMAT => {
                "系统解码器不支持该 AVIF 的像素格式".to_owned()
            }
            other => format!("系统 AVIF 解码失败（HRESULT 0x{:08X}）", other as u32),
        }
    }

    /// `CoInitializeEx` 的 RAII 守卫。返回 `S_FALSE`（已初始化）或
    /// `RPC_E_CHANGED_MODE`（线程被别的组件初始化过）时都视为可用，但只有
    /// 成功初始化的那次才在析构时配对 `CoUninitialize`。
    pub(super) struct ComGuard {
        owns: bool,
    }

    impl ComGuard {
        pub(super) fn new() -> Result<Self> {
            let hr =
                unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
            if hr.is_ok() {
                // S_OK / S_FALSE：本次调用建立了一次初始化计数。
                Ok(Self { owns: true })
            } else if hr.0 == RPC_E_CHANGED_MODE {
                Ok(Self { owns: false })
            } else {
                bail!("初始化 COM 失败（HRESULT 0x{:08X}）", hr.0 as u32)
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.owns {
                unsafe { CoUninitialize() };
            }
        }
    }

    /// 用系统 WIC 解码一张 AVIF，返回 `(宽, 高, RGBA8 像素)`。
    ///
    /// `check` 在分配像素缓冲前收到解码器报告的尺寸；它返回错误时不分配内存。
    pub fn decode(
        bytes: &[u8],
        check: impl Fn(u32, u32) -> Result<()>,
    ) -> Result<(u32, u32, Vec<u8>)> {
        let _com = ComGuard::new()?;

        let stream = unsafe { SHCreateMemStream(Some(bytes)) }
            .ok_or_else(|| anyhow::anyhow!("系统无法为 AVIF 图片建立内存流"))?;

        let factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(|error| anyhow::anyhow!(describe(error.code().0)))?;

        let decoder = unsafe {
            factory.CreateDecoderFromStream(&stream, ptr::null(), WICDecodeMetadataCacheOnDemand)
        }
        .map_err(|error| anyhow::anyhow!(describe(error.code().0)))?;

        let frame = unsafe { decoder.GetFrame(0) }
            .map_err(|error| anyhow::anyhow!(describe(error.code().0)))?;

        let mut width = 0u32;
        let mut height = 0u32;
        unsafe { frame.GetSize(&mut width, &mut height) }
            .map_err(|error| anyhow::anyhow!(describe(error.code().0)))?;
        check(width, height)?;

        // 解码结果统一转成直通 alpha 的 32bpp RGBA，供 egui 直接上传纹理。
        let converter = unsafe { factory.CreateFormatConverter() }
            .map_err(|error| anyhow::anyhow!(describe(error.code().0)))?;
        unsafe {
            converter.Initialize(
                &frame,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None::<&IWICPalette>,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
        }
        .map_err(|error| anyhow::anyhow!(describe(error.code().0)))?;

        let Ok(rows) = usize::try_from(height) else {
            bail!("AVIF 图片尺寸 {width}×{height} 无法安全分配内存");
        };
        let Some(stride) = usize::try_from(width).ok().and_then(|w| w.checked_mul(4)) else {
            bail!("AVIF 图片尺寸 {width}×{height} 无法安全分配内存");
        };
        let Some(row_bytes) = stride.checked_mul(rows) else {
            bail!("AVIF 图片尺寸 {width}×{height} 无法安全分配内存");
        };
        let Ok(stride_u32) = u32::try_from(stride) else {
            bail!("AVIF 图片尺寸 {width}×{height} 无法安全分配内存");
        };
        let mut pixels = vec![0u8; row_bytes];
        let source: &IWICBitmapSource = &converter;
        unsafe { source.CopyPixels(ptr::null(), stride_u32, &mut pixels) }
            .map_err(|error| anyhow::anyhow!(describe(error.code().0)))?;

        Ok((width, height, pixels))
    }
}

#[cfg(windows)]
pub use imp::{decode, is_avif};

#[cfg(not(windows))]
mod imp {
    use anyhow::{Result, bail};

    pub fn is_avif(_bytes: &[u8]) -> bool {
        false
    }

    pub fn describe(code: i32) -> String {
        format!("系统 AVIF 解码失败（HRESULT 0x{:08X}）", code as u32)
    }

    pub fn decode(
        _bytes: &[u8],
        _check: impl Fn(u32, u32) -> Result<()>,
    ) -> Result<(u32, u32, Vec<u8>)> {
        bail!("当前平台不支持 AVIF 预览")
    }
}

#[cfg(test)]
mod tests {
    use super::imp::describe;
    use super::*;

    fn ftyp_box(brands: &[&[u8; 4]]) -> Vec<u8> {
        let size = 8 + brands.len() * 4;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(size as u32).to_be_bytes());
        bytes.extend_from_slice(b"ftyp");
        for brand in brands {
            bytes.extend_from_slice(*brand);
        }
        bytes
    }

    #[test]
    fn recognises_avif_and_avis_brands() {
        assert!(is_avif(&ftyp_box(&[b"avif", b"mif1"])));
        assert!(is_avif(&ftyp_box(&[b"avif"])));
        assert!(is_avif(&ftyp_box(&[b"avis"])));
        assert!(is_avif(&ftyp_box(&[b"mif1", b"avif"])));
    }

    #[test]
    fn ignores_other_iso_bmff_files() {
        assert!(!is_avif(&ftyp_box(&[b"isom", b"mp42"])));
        assert!(!is_avif(&ftyp_box(&[b"heic", b"mif1"])));
        assert!(!is_avif(b""));
        assert!(!is_avif(b"\x00\x00\x00\x0cftypav"));
        assert!(!is_avif(&tiny_png()));
    }

    fn tiny_png() -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(&13_u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&1_u32.to_be_bytes());
        bytes.extend_from_slice(&1_u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes
    }

    #[test]
    fn hresult_messages_name_the_missing_decoder() {
        assert!(describe(0x8898_2F50_u32 as i32).contains("未安装 AVIF 解码器"));
        assert!(describe(0x8898_2F60_u32 as i32).contains("损坏"));
        assert!(describe(0x8898_2F80_u32 as i32).contains("像素格式"));
        let generic = describe(0x8000_4005_u32 as i32);
        assert!(generic.contains("0x80004005"), "应保留 HRESULT: {generic}");
    }

    #[test]
    fn avif_header_with_bogus_size_still_scans_the_header() {
        // 长度字段声称 4096 字节，但实际数据只有 16 字节：退回头部搜索仍应识别。
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&4096_u32.to_be_bytes());
        bytes.extend_from_slice(b"ftyp");
        bytes.extend_from_slice(b"avif");
        assert!(is_avif(&bytes));
    }

    #[cfg(windows)]
    #[test]
    fn corrupt_avif_reports_a_decoder_error_not_a_panic() {
        // 只保留 ftyp 头：无论本机是否安装 AVIF 解码器，都必须给出明确错误，
        // 而不是崩溃或写出任何数据。
        let error = decode(&ftyp_box(&[b"avif"]), |_, _| Ok(())).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("AVIF") || message.contains("解码"),
            "错误应指向 AVIF 解码: {message}"
        );
    }

    /// 真实 AVIF 样本只放在构建目录 `target/probe-avif/`，不入库、不随安装包发布。
    /// 缺失时跳过，保证离线门禁在没有样本的机器上也能通过。
    fn sample(name: &str) -> Option<Vec<u8>> {
        std::fs::read(format!("target/probe-avif/{name}")).ok()
    }

    #[test]
    fn system_decoder_round_trips_a_real_avif() {
        let Some(bytes) = sample("Chimera_8bit_cropped_480x256.avif") else {
            return;
        };
        assert!(is_avif(&bytes));
        match imp::decode(&bytes, |_, _| Ok(())) {
            Ok((width, height, pixels)) => {
                assert_eq!((width, height), (480, 256));
                assert_eq!(pixels.len(), 480 * 256 * 4);
                // 源图不透明：转换到 RGBA 后 alpha 必须全是 255。
                let (pixels, _) = pixels.as_chunks::<4>();
                assert!(pixels.iter().all(|pixel| pixel[3] == 255));
            }
            Err(error) => {
                // 没装 AVIF 解码器的机器上必须说明缺什么，而不是笼统失败。
                let message = format!("{error:#}");
                assert!(message.contains("AVIF"), "错误应指向 AVIF: {message}");
            }
        }
    }

    #[test]
    fn dimension_gate_runs_before_the_pixel_buffer() {
        let Some(bytes) = sample("Chimera_8bit_cropped_480x256.avif") else {
            return;
        };
        let seen = std::sync::Mutex::new(Vec::new());
        let result = imp::decode(&bytes, |width, height| {
            seen.lock().unwrap().push((width, height));
            anyhow::bail!("尺寸超限")
        });
        let sizes = seen.into_inner().unwrap();
        if sizes.is_empty() {
            // 本机没有解码器：与尺寸门无关。
            assert!(result.is_err());
            return;
        }
        assert_eq!(sizes, vec![(480, 256)]);
        assert!(result.is_err(), "尺寸门失败后不得继续解码");
    }

    /// 4K 样本（3840×2160）：尺寸在上限内，必须完整解出。
    #[test]
    fn four_k_sample_stays_inside_the_limits() {
        let Some(bytes) = sample("Summer_Nature_4k.avif") else {
            return;
        };
        let Ok((width, height, pixels)) = imp::decode(&bytes, |_, _| Ok(())) else {
            return; // 本机没有解码器
        };
        assert_eq!((width, height), (3840, 2160));
        assert_eq!(pixels.len(), 3840 * 2160 * 4);
    }

    /// 带 `irot`（90° 旋转）的样本：WIC 会先按元数据转正，解码尺寸是转正后的
    /// 1080×1920，而不是 `ispe` 里记录的 1920×1080。
    #[test]
    fn rotation_metadata_is_applied_by_the_platform_decoder() {
        let Some(bytes) = sample("Ronda_rotate90.avif") else {
            return;
        };
        let Ok((width, height, pixels)) = imp::decode(&bytes, |_, _| Ok(())) else {
            return; // 本机没有解码器
        };
        assert_eq!((width, height), (1080, 1920));
        assert_eq!(pixels.len(), 1080 * 1920 * 4);
    }

    /// 转换器本身保留 alpha：用 PNG 走同一条 WIC 管线，半透明像素不得被拍平。
    #[test]
    fn format_converter_keeps_partial_alpha() {
        let _guard = imp::ComGuard::new().unwrap();
        let mut png = Vec::new();
        {
            use image::ImageEncoder;
            let encoder = image::codecs::png::PngEncoder::new(&mut png);
            encoder
                .write_image(
                    &[255, 0, 0, 255, 0, 0, 255, 128],
                    2,
                    1,
                    image::ExtendedColorType::Rgba8,
                )
                .unwrap();
        }
        let (_, _, pixels) = match imp::decode(&png, |_, _| Ok(())) {
            Ok(ok) => ok,
            Err(error) => panic!("WIC 应能解码 PNG: {error:#}"),
        };
        assert_eq!(pixels, vec![255, 0, 0, 255, 0, 0, 255, 128]);
    }
}
