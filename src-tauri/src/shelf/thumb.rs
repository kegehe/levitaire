//! 暂存架条目的预览缩略图。
//!
//! 图片：优先 `image` 解码后缩到最长边 320；`image` 解不了的格式（如 AVIF）再走
//! Windows Shell 缩略图兜底。视频：仅走 Shell。
//! Shell 走的是 `IShellItemImageFactory::GetImage`（资源管理器同款缩略图，
//! 编解码器缺失时 THUMBNAILONLY 会失败，上层回落到类型渐变兜底）。
//! 结果是 data URL，直接塞进 `<img src>`，不经 asset protocol、不暴露文件路径。

use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;

use base64::Engine as _;
use image::GenericImageView as _;

const THUMB_MAX: u32 = 320;
const JPEG_QUALITY: u8 = 82;
/// 解码前的像素数上限（约 80MP / 320MB RGBA）。超大图直接拒绝，
/// 避免为一个缩略图把内存顶上几个 GB（回落到类型渐变即可）。
const MAX_DECODE_PIXELS: u64 = 80_000_000;
/// Shell 返回位图的像素数上限（16MP ≈ 64MB BGRA）。只挡异常尺寸，不影响正常缩略图。
const MAX_THUMB_SOURCE_PIXELS: u64 = 16_000_000;

/// 按扩展名分类可出缩略图的媒体。返回 "image" / "video"，其余 None。
///
/// 图片清单可大于 `image` 依赖实际开启的特性（Cargo.toml）：解不了的格式会落到
/// Shell 缩略图兜底，再失败才回落类型渐变。
pub(crate) fn media_kind(name: &str) -> Option<&'static str> {
    let ext = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "ico" | "avif" => {
            Some("image")
        }
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "m4v" | "wmv" | "flv" | "mpg" | "mpeg" | "ts"
        | "3gp" => Some("video"),
        _ => None,
    }
}

/// 生成条目缩略图 data URL。失败返回 Err，由调用方决定回落。
pub(crate) fn render_thumb(path: &Path, kind: &str) -> Result<String, String> {
    let rgba = match kind {
        // 先用 image 解码（不依赖系统编解码器）；AVIF 等未开特性的格式交给 Shell。
        "image" => image_thumb(path).or_else(|error| {
            shell_thumb(path)
                .map_err(|shell_error| format!("{error}；Shell 兜底也失败：{shell_error}"))
        })?,
        "video" => shell_thumb(path)?,
        _ => return Err("不是可出缩略图的类型".to_string()),
    };
    encode_jpeg_data_url(&rgba)
}

fn encode_jpeg_data_url(rgba: &image::RgbaImage) -> Result<String, String> {
    let flat = image::DynamicImage::ImageRgba8(rgba.clone()).to_rgb8();
    let mut out = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
    flat.write_with_encoder(encoder)
        .map_err(|error| format!("缩略图编码失败：{error}"))?;
    Ok(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(out)
    ))
}

fn image_thumb(path: &Path) -> Result<image::RgbaImage, String> {
    // 先只读头部拿尺寸（不做全量解码），超限直接拒绝。
    let (width, height) = image::ImageReader::open(path)
        .map_err(|error| format!("打开文件失败：{error}"))?
        .into_dimensions()
        .map_err(|error| format!("图片解码失败：{error}"))?;
    if u64::from(width) * u64::from(height) > MAX_DECODE_PIXELS {
        return Err("图片过大，不生成缩略图".to_string());
    }
    let img = image::ImageReader::open(path)
        .map_err(|error| format!("打开文件失败：{error}"))?
        .decode()
        .map_err(|error| format!("图片解码失败：{error}"))?;
    let (width, height) = img.dimensions();
    let scaled = if width > THUMB_MAX || height > THUMB_MAX {
        img.thumbnail(THUMB_MAX, THUMB_MAX)
    } else {
        img
    };
    Ok(scaled.to_rgba8())
}

/// Shell 缩略图：视频封面与 image 解不了的图片共用（系统装了对应编解码器就有画面）。
fn shell_thumb(path: &Path) -> Result<image::RgbaImage, String> {
    use windows::core::Interface as _;
    use windows::Win32::Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, DIB_RGB_COLORS, HBITMAP,
    };
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK,
        SIIGBF_THUMBNAILONLY,
    };

    // Shell 接口要求线程初始化过 COM；tokio 工作线程不一定初始化过，缺了就补 MTA。
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let hbitmap: HBITMAP = unsafe {
        let shell_item =
            SHCreateItemFromParsingName::<_, _, windows::Win32::UI::Shell::IShellItem>(
                windows::core::PCWSTR(wide.as_ptr()),
                None,
            )
            .map_err(|error| format!("Shell 打开失败：{error}"))?;
        let factory: IShellItemImageFactory = shell_item
            .cast()
            .map_err(|error| format!("缩略图接口不可用：{error}"))?;
        factory
            .GetImage(
                windows::Win32::Foundation::SIZE {
                    cx: THUMB_MAX as i32,
                    cy: THUMB_MAX as i32,
                },
                SIIGBF_BIGGERSIZEOK | SIIGBF_THUMBNAILONLY,
            )
            .map_err(|error| format!("Shell 缩略图提取失败：{error}"))?
    };

    unsafe {
        let mut bitmap = BITMAP::default();
        if GetObjectW(
            hbitmap.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bitmap as *mut BITMAP as *mut _),
        ) == 0
        {
            let _ = DeleteObject(hbitmap.into());
            return Err("读取位图信息失败".to_string());
        }
        let (width, height) = (bitmap.bmWidth as u32, bitmap.bmHeight.unsigned_abs());
        // Shell 一般按请求尺寸返回；SIIGBF_BIGGERSIZEOK 允许它给更大的缓存图。
        // 这里只做内存安全上限：一枚 320px 的缩略图不该出现 16MP 以上的位图，
        // 拿到异常尺寸就报错回落（调用方本来就会退到类型渐变）。
        if width == 0
            || height == 0
            || u64::from(width) * u64::from(height) > MAX_THUMB_SOURCE_PIXELS
        {
            let _ = DeleteObject(hbitmap.into());
            return Err("缩略图尺寸异常".to_string());
        }
        let hdc = GetDC(None);
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // 负高度 = 自顶向下的行序，省一次上下翻转
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
        let copied = GetDIBits(
            hdc,
            hbitmap,
            0,
            height,
            Some(pixels.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, hdc);
        let _ = DeleteObject(hbitmap.into());
        if copied == 0 {
            return Err("读取位图像素失败".to_string());
        }
        // Shell 给的是 BGRA，翻成 RGBA
        for chunk in pixels.chunks_exact_mut(4) {
            chunk.swap(0, 2);
        }
        image::RgbaImage::from_raw(width, height, pixels)
            .ok_or_else(|| "位图像素长度不符".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder as _;

    /// 测试用临时文件，Drop 时删除。
    struct TempImage(std::path::PathBuf);

    impl Drop for TempImage {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn temp_path(ext: &str) -> TempImage {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        TempImage(std::env::temp_dir().join(format!(
            "levitaire-thumb-test-{}-{unique}.{ext}",
            std::process::id()
        )))
    }

    /// 4×4 RGBA 样本（宽高都远小于 THUMB_MAX，缩略图不触发缩放）。
    fn sample_rgba() -> Vec<u8> {
        (0..16u8)
            .flat_map(|i| [i * 16, 255 - i * 16, 128, 255])
            .collect()
    }

    #[test]
    fn media_kind_covers_common_media() {
        for name in [
            "a.webp", "a.WEBP", "a.tif", "a.TIFF", "a.avif", "a.ico", "a.png",
        ] {
            assert_eq!(media_kind(name), Some("image"), "{name}");
        }
        assert_eq!(media_kind("a.mp4"), Some("video"));
        assert_eq!(media_kind("a.txt"), None);
        assert_eq!(media_kind("noext"), None);
    }

    /// WebP 必须由 `image` 直接解码，不能依赖 Shell 兜底（Cargo.toml 是否开了 webp 特性）。
    #[test]
    fn image_thumb_decodes_webp() {
        let mut encoded = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut encoded)
            .encode(&sample_rgba(), 4, 4, image::ExtendedColorType::Rgba8)
            .expect("编码测试 WebP 失败");
        let temp = temp_path("webp");
        std::fs::write(&temp.0, encoded).unwrap();
        let rgba = image_thumb(&temp.0).expect("WebP 应能由 image 解码");
        assert_eq!(rgba.dimensions(), (4, 4));
    }

    /// TIFF 同上（Cargo.toml 是否开了 tiff 特性）。
    #[test]
    fn image_thumb_decodes_tiff() {
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::codecs::tiff::TiffEncoder::new(&mut cursor)
            .write_image(&sample_rgba(), 4, 4, image::ExtendedColorType::Rgba8)
            .expect("编码测试 TIFF 失败");
        let temp = temp_path("tiff");
        std::fs::write(&temp.0, cursor.into_inner()).unwrap();
        let rgba = image_thumb(&temp.0).expect("TIFF 应能由 image 解码");
        assert_eq!(rgba.dimensions(), (4, 4));
    }

    /// 端到端：WebP 经 render_thumb 的图片分支产出 JPEG data URL。
    /// （解码失败时 Shell 兜底在 Win11 上也可能成功，故此用例只校验产物格式，
    /// 是否真正走 image 解码由 `image_thumb_decodes_webp` 保证。）
    #[test]
    fn render_thumb_returns_jpeg_data_url_for_webp() {
        let mut encoded = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut encoded)
            .encode(&sample_rgba(), 4, 4, image::ExtendedColorType::Rgba8)
            .expect("编码测试 WebP 失败");
        let temp = temp_path("webp");
        std::fs::write(&temp.0, encoded).unwrap();
        let url = render_thumb(&temp.0, "image").expect("应能生成缩略图");
        assert!(url.starts_with("data:image/jpeg;base64,"), "{url}");
    }
}
