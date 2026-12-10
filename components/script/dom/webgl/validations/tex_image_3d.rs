/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use js::jsapi::Type;
use js::typedarray::ArrayBufferView;
use servo_canvas_traits::webgl::WebGLError::*;
use servo_canvas_traits::webgl::{TexDataType, TexFormat};

use super::WebGLValidator;
use super::tex_image_2d::{
    TexImageValidationError, bound_texture, valid_s3tc_dimension, validate_internal_format,
    validate_sub_image_compatibility, validate_tex_format_and_type,
};
use super::types::TexImageTarget;
use crate::dom::bindings::root::DomRoot;
use crate::dom::webgl::webglrenderingcontext::WebGLRenderingContext;
use crate::dom::webgl::webgltexture::{TexCompression, TexCompressionValidation, WebGLTexture};

pub(crate) struct CommonTexImage3DValidator<'a> {
    context: &'a WebGLRenderingContext,
    target: u32,
    level: i32,
    internal_format: u32,
    width: i32,
    height: i32,
    depth: i32,
    border: i32,
}

pub(crate) struct CommonTexImage3DValidatorResult {
    pub(crate) texture: DomRoot<WebGLTexture>,
    pub(crate) target: TexImageTarget,
    pub(crate) level: u32,
    pub(crate) internal_format: TexFormat,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) depth: u32,
    pub(crate) border: u32,
}

impl WebGLValidator for CommonTexImage3DValidator<'_> {
    type Error = TexImageValidationError;
    type ValidatedOutput = CommonTexImage3DValidatorResult;
    fn validate(self) -> Result<Self::ValidatedOutput, TexImageValidationError> {
        // GL_INVALID_ENUM is generated if target is not GL_TEXTURE_3D or GL_TEXTURE_2D_ARRAY.
        let target = match TexImageTarget::from_gl_constant(self.target) {
            Some(target) if target.dimensions() == 3 => target,
            _ => {
                self.context.webgl_error(InvalidEnum);
                return Err(TexImageValidationError::InvalidTextureTarget(self.target));
            },
        };

        let texture = bound_texture(self.context, target)?;
        let internal_format = validate_internal_format(self.context, self.internal_format)?;

        // GL_INVALID_VALUE is generated if width, height, depth or level is less than 0.
        if self.width < 0 || self.height < 0 || self.depth < 0 {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::NegativeDimension);
        }
        if self.level < 0 {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::NegativeLevel);
        }
        let width = self.width as u32;
        let height = self.height as u32;
        let depth = self.depth as u32;
        let level = self.level as u32;

        // A 2D array takes its width and height limit from GL_MAX_TEXTURE_SIZE and its
        // layer count from GL_MAX_ARRAY_TEXTURE_LAYERS (OpenGL ES 3.0.6 section 3.8.3).
        let limits = self.context.limits();
        let (max_size, max_layers) = match target {
            TexImageTarget::Texture2DArray => {
                (limits.max_tex_size, Some(limits.max_array_texture_layers))
            },
            _ => (limits.max_3d_tex_size, None),
        };

        // GL_INVALID_VALUE may be generated if level is greater than log2(max_size).
        if level > max_size.ilog2() {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::LevelTooHigh);
        }

        // The size limit halves at each level; the layer limit holds at every level.
        let max_size_for_level = max_size >> level;
        let max_depth = max_layers.unwrap_or(max_size_for_level);
        if width > max_size_for_level || height > max_size_for_level || depth > max_depth {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::TextureTooBig);
        }

        // GL_INVALID_VALUE is generated if border is not 0 or 1.
        if !(self.border == 0 || self.border == 1) {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::InvalidBorder);
        }

        Ok(CommonTexImage3DValidatorResult {
            texture,
            target,
            level,
            internal_format,
            width,
            height,
            depth,
            border: self.border as u32,
        })
    }
}

impl<'a> CommonTexImage3DValidator<'a> {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        context: &'a WebGLRenderingContext,
        target: u32,
        level: i32,
        internal_format: u32,
        width: i32,
        height: i32,
        depth: i32,
        border: i32,
    ) -> Self {
        CommonTexImage3DValidator {
            context,
            target,
            level,
            internal_format,
            width,
            height,
            depth,
            border,
        }
    }
}

pub(crate) struct TexImage3DValidator<'a> {
    common_validator: CommonTexImage3DValidator<'a>,
    format: u32,
    data_type: u32,
    data: &'a Option<ArrayBufferView>,
}

impl<'a> TexImage3DValidator<'a> {
    /// TODO: Move data validation logic here.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        context: &'a WebGLRenderingContext,
        target: u32,
        level: i32,
        internal_format: u32,
        width: i32,
        height: i32,
        depth: i32,
        border: i32,
        format: u32,
        data_type: u32,
        data: &'a Option<ArrayBufferView>,
    ) -> Self {
        TexImage3DValidator {
            common_validator: CommonTexImage3DValidator::new(
                context,
                target,
                level,
                internal_format,
                width,
                height,
                depth,
                border,
            ),
            format,
            data_type,
            data,
        }
    }
}

/// The validated result of a TexImage2DValidator-validated call.
pub(crate) struct TexImage3DValidatorResult {
    /// NB: width, height and level are already unsigned after validation.
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) depth: u32,
    pub(crate) level: u32,
    pub(crate) border: u32,
    pub(crate) texture: DomRoot<WebGLTexture>,
    pub(crate) target: TexImageTarget,
    pub(crate) internal_format: TexFormat,
    pub(crate) format: TexFormat,
    pub(crate) data_type: TexDataType,
}

/// TexImage3d validator as per
/// <https://www.khronos.org/opengles/sdk/docs/man/xhtml/glTexImage3D.xml>
impl WebGLValidator for TexImage3DValidator<'_> {
    type ValidatedOutput = TexImage3DValidatorResult;
    type Error = TexImageValidationError;

    fn validate(self) -> Result<Self::ValidatedOutput, TexImageValidationError> {
        let context = self.common_validator.context;
        let CommonTexImage3DValidatorResult {
            texture,
            target,
            level,
            internal_format,
            width,
            height,
            depth,
            border,
        } = self.common_validator.validate()?;

        // GL_INVALID_ENUM is generated if format is not an accepted format constant.
        // Format constants other than GL_STENCIL_INDEX and GL_DEPTH_COMPONENT are accepted.
        let version = context.webgl_version();
        let data_type = match TexDataType::from_webgl_constant(self.data_type, version) {
            Some(data_type) if data_type.required_webgl_version() <= version => data_type,
            _ => {
                context.webgl_error(InvalidEnum);
                return Err(TexImageValidationError::InvalidDataType);
            },
        };
        let format = match TexFormat::from_gl_constant(self.format) {
            Some(format) if format.required_webgl_version() <= context.webgl_version() => format,
            _ => {
                context.webgl_error(InvalidEnum);
                return Err(TexImageValidationError::InvalidTextureFormat);
            },
        };

        // GL_INVALID_OPERATION is generated if format does not match
        // internal_format.
        if format != internal_format.to_unsized() {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::TextureFormatMismatch);
        }

        if !internal_format.compatible_data_types().contains(&data_type) {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::TextureFormatMismatch);
        }

        // GL_INVALID_OPERATION is generated if target is GL_TEXTURE_3D and
        // format is GL_DEPTH_COMPONENT, or GL_DEPTH_STENCIL.
        if target == TexImageTarget::Texture3D &&
            (format == TexFormat::DepthComponent || format == TexFormat::DepthStencil)
        {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::InvalidTypeForFormat);
        }

        // If srcData is non-null, the type of srcData must match the type according to
        // the above table; otherwise, generate an INVALID_OPERATION error.
        let element_size = data_type.element_size();
        let received_size = match self.data {
            Some(buf) => match buf.get_array_type() {
                Type::Int8 => 1,
                Type::Uint8 => 1,
                Type::Int16 => 2,
                Type::Uint16 => 2,
                Type::Int32 => 4,
                Type::Uint32 => 4,
                Type::Float32 => 4,
                _ => {
                    context.webgl_error(InvalidOperation);
                    return Err(TexImageValidationError::InvalidTypeForFormat);
                },
            },
            None => element_size,
        };
        if received_size != element_size {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::InvalidTypeForFormat);
        }

        Ok(TexImage3DValidatorResult {
            width,
            height,
            depth,
            level,
            border,
            texture,
            target,
            internal_format,
            format,
            data_type,
        })
    }
}

pub(crate) struct TexSubImage3DValidator<'a> {
    context: &'a WebGLRenderingContext,
    target: u32,
    level: i32,
    xoffset: i32,
    yoffset: i32,
    zoffset: i32,
    width: i32,
    height: i32,
    depth: i32,
    format: u32,
    data_type: u32,
}

impl<'a> TexSubImage3DValidator<'a> {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        context: &'a WebGLRenderingContext,
        target: u32,
        level: i32,
        xoffset: i32,
        yoffset: i32,
        zoffset: i32,
        width: i32,
        height: i32,
        depth: i32,
        format: u32,
        data_type: u32,
    ) -> Self {
        Self {
            context,
            target,
            level,
            xoffset,
            yoffset,
            zoffset,
            width,
            height,
            depth,
            format,
            data_type,
        }
    }
}

pub(crate) struct TexSubImage3DValidatorResult {
    pub(crate) target: TexImageTarget,
    pub(crate) level: u32,
    pub(crate) xoffset: i32,
    pub(crate) yoffset: i32,
    pub(crate) zoffset: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) depth: u32,
    pub(crate) format: TexFormat,
    pub(crate) data_type: TexDataType,
}

impl WebGLValidator for TexSubImage3DValidator<'_> {
    type ValidatedOutput = TexSubImage3DValidatorResult;
    type Error = TexImageValidationError;

    fn validate(self) -> Result<Self::ValidatedOutput, TexImageValidationError> {
        let target = match TexImageTarget::from_gl_constant(self.target) {
            Some(target) if target.dimensions() == 3 => target,
            _ => {
                self.context.webgl_error(InvalidEnum);
                return Err(TexImageValidationError::InvalidTextureTarget(self.target));
            },
        };

        let (format, data_type) =
            validate_tex_format_and_type(self.context, self.format, self.data_type)?;

        if self.level < 0 {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::NegativeLevel);
        }
        if self.xoffset < 0 || self.yoffset < 0 || self.zoffset < 0 {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::InvalidOffsets);
        }
        if self.width < 0 || self.height < 0 || self.depth < 0 {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::NegativeDimension);
        }

        let level = self.level as u32;
        let width = self.width as u32;
        let height = self.height as u32;
        let depth = self.depth as u32;

        let limits = self.context.limits();
        let max_size = match target {
            TexImageTarget::Texture2DArray => limits.max_tex_size,
            _ => limits.max_3d_tex_size,
        };
        if max_size == 0 || level > max_size.ilog2() {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::LevelTooHigh);
        }

        let texture = bound_texture(self.context, target)?;
        let Some(image_info) = texture.image_info_for_target(&target, level) else {
            self.context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::MissingBaseTexture);
        };

        if target == TexImageTarget::Texture3D &&
            (format == TexFormat::DepthComponent || format == TexFormat::DepthStencil)
        {
            self.context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::InvalidTypeForFormat);
        }

        validate_sub_image_compatibility(self.context, &image_info, format, data_type)?;

        if (self.xoffset as u32)
            .checked_add(width)
            .is_none_or(|end| end > image_info.width()) ||
            (self.yoffset as u32)
                .checked_add(height)
                .is_none_or(|end| end > image_info.height()) ||
            (self.zoffset as u32)
                .checked_add(depth)
                .is_none_or(|end| end > image_info.depth())
        {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::InvalidOffsets);
        }

        Ok(TexSubImage3DValidatorResult {
            target,
            level,
            xoffset: self.xoffset,
            yoffset: self.yoffset,
            zoffset: self.zoffset,
            width,
            height,
            depth,
            format,
            data_type,
        })
    }
}

/// compressedTexImage3D・compressedTexSubImage3D の共通の検証結果。
pub(crate) struct CompressedTexImage3DValidatorResult {
    pub(crate) texture: DomRoot<WebGLTexture>,
    pub(crate) target: TexImageTarget,
    pub(crate) level: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) depth: u32,
    pub(crate) compression: TexCompression,
}

/// 圧縮形式の 1 層ぶんのブロック数 × 層数 × ブロックのバイト数が data の長さと一致するか。
fn valid_compressed_data_len_3d(
    data_len: usize,
    width: u32,
    height: u32,
    depth: u32,
    compression: &TexCompression,
) -> bool {
    let blocks_hor = width.div_ceil(compression.block_width as u32) as u64;
    let blocks_ver = height.div_ceil(compression.block_height as u32) as u64;
    let required = blocks_hor * blocks_ver * depth as u64 * compression.bytes_per_block as u64;
    data_len as u64 == required
}

/// 圧縮形式の取得と、TEXTURE_3D の拒否・data の長さの検証。両関数で共通。
fn validate_compression(
    context: &WebGLRenderingContext,
    target: TexImageTarget,
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    data_len: usize,
) -> Result<TexCompression, TexImageValidationError> {
    // GL_INVALID_ENUM: 対応していない圧縮形式（拡張が有効でないものを含む）。
    let Some(compression) = context
        .extension_manager()
        .get_tex_compression_format(format)
    else {
        context.webgl_error(InvalidEnum);
        return Err(TexImageValidationError::InvalidCompressionFormat);
    };
    // 対応している圧縮形式はどれも 3D の配置を持たない（2D 配列のみ）。
    // texStorage3D の検証と同じく GL_INVALID_OPERATION にする。
    if target == TexImageTarget::Texture3D {
        context.webgl_error(InvalidOperation);
        return Err(TexImageValidationError::InvalidTextureFormat);
    }
    // GL_INVALID_VALUE: imageSize が形式・大きさと合わない。
    if !valid_compressed_data_len_3d(data_len, width, height, depth, &compression) {
        context.webgl_error(InvalidValue);
        return Err(TexImageValidationError::TextureFormatMismatch);
    }
    Ok(compression)
}

/// <https://registry.khronos.org/webgl/specs/latest/2.0/#3.7.6>
pub(crate) struct CompressedTexImage3DValidator<'a> {
    common_validator: CommonTexImage3DValidator<'a>,
    data_len: usize,
}

impl<'a> CompressedTexImage3DValidator<'a> {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        context: &'a WebGLRenderingContext,
        target: u32,
        level: i32,
        internal_format: u32,
        width: i32,
        height: i32,
        depth: i32,
        border: i32,
        data_len: usize,
    ) -> Self {
        CompressedTexImage3DValidator {
            common_validator: CommonTexImage3DValidator::new(
                context,
                target,
                level,
                internal_format,
                width,
                height,
                depth,
                border,
            ),
            data_len,
        }
    }
}

impl WebGLValidator for CompressedTexImage3DValidator<'_> {
    type Error = TexImageValidationError;
    type ValidatedOutput = CompressedTexImage3DValidatorResult;

    fn validate(self) -> Result<Self::ValidatedOutput, TexImageValidationError> {
        let context = self.common_validator.context;
        let CommonTexImage3DValidatorResult {
            texture,
            target,
            level,
            internal_format,
            width,
            height,
            depth,
            border,
        } = self.common_validator.validate()?;

        // 圧縮形式では border は 0 のみ。
        if border != 0 {
            context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::InvalidBorder);
        }

        let compression = validate_compression(
            context,
            target,
            internal_format.as_gl_constant(),
            width,
            height,
            depth,
            self.data_len,
        )?;

        // GL_INVALID_OPERATION: 拡張が定める大きさの制約に合わない。
        let compression_valid = match compression.validation {
            TexCompressionValidation::S3TC => {
                valid_s3tc_dimension(level, width, compression.block_width as u32) &&
                    valid_s3tc_dimension(level, height, compression.block_height as u32)
            },
            TexCompressionValidation::None => true,
        };
        if !compression_valid {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::TextureFormatMismatch);
        }

        Ok(CompressedTexImage3DValidatorResult {
            texture,
            target,
            level,
            width,
            height,
            depth,
            compression,
        })
    }
}

/// <https://registry.khronos.org/webgl/specs/latest/2.0/#3.7.6>
pub(crate) struct CompressedTexSubImage3DValidator<'a> {
    common_validator: CommonTexImage3DValidator<'a>,
    xoffset: i32,
    yoffset: i32,
    zoffset: i32,
    data_len: usize,
}

impl<'a> CompressedTexSubImage3DValidator<'a> {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        context: &'a WebGLRenderingContext,
        target: u32,
        level: i32,
        xoffset: i32,
        yoffset: i32,
        zoffset: i32,
        width: i32,
        height: i32,
        depth: i32,
        format: u32,
        data_len: usize,
    ) -> Self {
        CompressedTexSubImage3DValidator {
            common_validator: CommonTexImage3DValidator::new(
                context, target, level, format, width, height, depth, 0,
            ),
            xoffset,
            yoffset,
            zoffset,
            data_len,
        }
    }
}

impl WebGLValidator for CompressedTexSubImage3DValidator<'_> {
    type Error = TexImageValidationError;
    type ValidatedOutput = CompressedTexImage3DValidatorResult;

    fn validate(self) -> Result<Self::ValidatedOutput, TexImageValidationError> {
        let context = self.common_validator.context;
        let CommonTexImage3DValidatorResult {
            texture,
            target,
            level,
            internal_format,
            width,
            height,
            depth,
            ..
        } = self.common_validator.validate()?;

        let compression = validate_compression(
            context,
            target,
            internal_format.as_gl_constant(),
            width,
            height,
            depth,
            self.data_len,
        )?;

        // GL_INVALID_OPERATION: その level の画像がまだ定義されていない。
        let Some(tex_info) = texture.image_info_for_target(&target, level) else {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::MissingBaseTexture);
        };

        // GL_INVALID_VALUE: オフセットが負、またはオフセット + 大きさが画像からはみ出す。
        if self.xoffset < 0 ||
            self.yoffset < 0 ||
            self.zoffset < 0 ||
            (self.xoffset as u64 + width as u64) > tex_info.width() as u64 ||
            (self.yoffset as u64 + height as u64) > tex_info.height() as u64 ||
            (self.zoffset as u64 + depth as u64) > tex_info.depth() as u64
        {
            context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::InvalidOffsets);
        }

        // GL_INVALID_OPERATION: format が画像の internal format と違う。
        if compression.format != tex_info.internal_format() {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::TextureFormatMismatch);
        }

        // GL_INVALID_OPERATION: S3TC ではブロック境界に揃っていない更新を拒む。
        if matches!(compression.validation, TexCompressionValidation::S3TC) {
            let block_width = compression.block_width as u32;
            let block_height = compression.block_height as u32;
            let (xoffset, yoffset) = (self.xoffset as u32, self.yoffset as u32);
            let aligned = xoffset.is_multiple_of(block_width) &&
                yoffset.is_multiple_of(block_height) &&
                (width.is_multiple_of(block_width) || xoffset + width == tex_info.width()) &&
                (height.is_multiple_of(block_height) || yoffset + height == tex_info.height());
            if !aligned {
                context.webgl_error(InvalidOperation);
                return Err(TexImageValidationError::TextureFormatMismatch);
            }
        }

        Ok(CompressedTexImage3DValidatorResult {
            texture,
            target,
            level,
            width,
            height,
            depth,
            compression,
        })
    }
}
