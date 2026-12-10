/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::{self, fmt};

use servo_canvas_traits::webgl::WebGLError::*;
use servo_canvas_traits::webgl::{TexDataType, TexFormat, WebGLVersion};

use super::WebGLValidator;
use super::types::TexImageTarget;
use crate::dom::bindings::root::DomRoot;
use crate::dom::webgl::webglrenderingcontext::WebGLRenderingContext;
use crate::dom::webgl::webgltexture::{
    ImageInfo, TexCompression, TexCompressionValidation, WebGLTexture,
};

/// The errors that the texImage* family of functions can generate.
#[derive(Debug)]
pub(crate) enum TexImageValidationError {
    /// An invalid texture target was passed, it contains the invalid target.
    InvalidTextureTarget(u32),
    /// The passed texture target was not bound.
    TextureTargetNotBound(u32),
    /// Invalid texture dimensions were given.
    InvalidCubicTextureDimensions,
    /// A negative level was passed.
    NegativeLevel,
    /// A level too high to be allowed by the implementation was passed.
    LevelTooHigh,
    /// A level less than an allowed minimal value was passed.
    LevelTooLow,
    /// A depth less than an allowed minimal value was passed.
    DepthTooLow,
    /// A negative width and height was passed.
    NegativeDimension,
    /// A bigger with and height were passed than what the implementation
    /// allows.
    TextureTooBig,
    /// An invalid data type was passed.
    InvalidDataType,
    /// An invalid texture format was passed.
    InvalidTextureFormat,
    /// Format did not match internal_format.
    TextureFormatMismatch,
    /// Invalid data type for the given format.
    InvalidTypeForFormat,
    /// Invalid border
    InvalidBorder,
    /// Expected a power of two texture.
    NonPotTexture,
    /// Unrecognized texture compression format.
    InvalidCompressionFormat,
    /// Invalid X/Y texture offset parameters.
    InvalidOffsets,
    /// No base image has been defined for this texture target and level.
    MissingBaseTexture,
    /// The texture already has immutable storage.
    ImmutableTexture,
}

impl std::error::Error for TexImageValidationError {}

impl fmt::Display for TexImageValidationError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        use self::TexImageValidationError::*;
        let description = match *self {
            InvalidTextureTarget(texture_id) => &format!("Invalid texture target ({texture_id})"),
            TextureTargetNotBound(texture_id) => &format!("Texture was not bound {texture_id}"),
            InvalidCubicTextureDimensions => {
                "Invalid dimensions were given for a cubic texture target"
            },
            NegativeLevel => "A negative level was passed",
            LevelTooHigh => "Level too high",
            LevelTooLow => "Level too low",
            DepthTooLow => "Depth too low",
            NegativeDimension => "Negative dimensions were passed",
            TextureTooBig => "Dimensions given are too big",
            InvalidDataType => "Invalid data type",
            InvalidTextureFormat => "Invalid texture format",
            TextureFormatMismatch => "Texture format mismatch",
            InvalidTypeForFormat => "Invalid type for the given format",
            InvalidBorder => "Invalid border",
            NonPotTexture => "Expected a power of two texture",
            InvalidCompressionFormat => "Unrecognized texture compression format",
            InvalidOffsets => "Invalid X/Y texture offset parameters",
            MissingBaseTexture => "No base image defined for this texture target and level",
            ImmutableTexture => "Texture storage is immutable",
        };
        write!(f, "TexImageValidationError({})", description)
    }
}

/// Returns the texture bound to `target`. Generates `INVALID_OPERATION` if
/// none is bound.
pub(crate) fn bound_texture(
    context: &WebGLRenderingContext,
    target: TexImageTarget,
) -> Result<DomRoot<WebGLTexture>, TexImageValidationError> {
    context
        .textures()
        .active_texture_for_image_target(target)
        .ok_or_else(|| {
            context.webgl_error(InvalidOperation);
            TexImageValidationError::TextureTargetNotBound(target.as_gl_constant())
        })
}

/// Returns `internal_format` as a texture format this context accepts. Generates
/// `INVALID_ENUM` otherwise.
pub(crate) fn validate_internal_format(
    context: &WebGLRenderingContext,
    internal_format: u32,
) -> Result<TexFormat, TexImageValidationError> {
    match TexFormat::from_gl_constant(internal_format) {
        Some(format)
            if format.required_webgl_version() <= context.webgl_version() &&
                format.usable_as_internal() =>
        {
            Ok(format)
        },
        _ => {
            context.webgl_error(InvalidEnum);
            Err(TexImageValidationError::InvalidTextureFormat)
        },
    }
}

/// Parses and validates an unsized texture `format` and `data_type` for `texSubImage*`.
/// Generates `INVALID_ENUM` on invalid, disabled, sized, or version-unsupported values.
pub(crate) fn validate_tex_format_and_type(
    context: &WebGLRenderingContext,
    format: u32,
    data_type: u32,
) -> Result<(TexFormat, TexDataType), TexImageValidationError> {
    if !context.extension_manager().is_tex_type_enabled(data_type) {
        context.webgl_error(InvalidEnum);
        return Err(TexImageValidationError::InvalidDataType);
    }

    let version = context.webgl_version();
    let data_type = match TexDataType::from_webgl_constant(data_type, version) {
        Some(data_type) if data_type.required_webgl_version() <= version => data_type,
        _ => {
            context.webgl_error(InvalidEnum);
            return Err(TexImageValidationError::InvalidDataType);
        },
    };

    let format = match TexFormat::from_gl_constant(format) {
        Some(format)
            if format.required_webgl_version() <= version &&
                !format.is_sized() &&
                !format.is_compressed() =>
        {
            format
        },
        _ => {
            context.webgl_error(InvalidEnum);
            return Err(TexImageValidationError::InvalidTextureFormat);
        },
    };

    Ok((format, data_type))
}

/// Validates that `(format, data_type)` is compatible with an existing texture level's `image_info`.
/// Generates `INVALID_OPERATION` on mismatch or compressed textures.
pub(crate) fn validate_sub_image_compatibility(
    context: &WebGLRenderingContext,
    image_info: &ImageInfo,
    format: TexFormat,
    data_type: TexDataType,
) -> Result<(), TexImageValidationError> {
    let internal_format = image_info.internal_format();
    if internal_format.is_compressed() {
        context.webgl_error(InvalidOperation);
        return Err(TexImageValidationError::TextureFormatMismatch);
    }

    if format != internal_format.to_unsized() {
        context.webgl_error(InvalidOperation);
        return Err(TexImageValidationError::TextureFormatMismatch);
    }

    let type_compatible = if internal_format.is_sized() {
        internal_format.compatible_data_types().contains(&data_type)
    } else {
        image_info.data_type() == Some(data_type)
    };
    if !type_compatible {
        context.webgl_error(InvalidOperation);
        return Err(TexImageValidationError::InvalidTypeForFormat);
    }

    match data_type {
        TexDataType::UnsignedShort4444 | TexDataType::UnsignedShort5551
            if format != TexFormat::RGBA =>
        {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::InvalidTypeForFormat);
        },
        TexDataType::UnsignedShort565 if format != TexFormat::RGB => {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::InvalidTypeForFormat);
        },
        _ => {},
    }

    Ok(())
}

pub(crate) struct CommonTexImage2DValidator<'a> {
    context: &'a WebGLRenderingContext,
    target: u32,
    level: i32,
    internal_format: u32,
    width: i32,
    height: i32,
    border: i32,
}

pub(crate) struct CommonTexImage2DValidatorResult {
    pub(crate) texture: DomRoot<WebGLTexture>,
    pub(crate) target: TexImageTarget,
    pub(crate) level: u32,
    pub(crate) internal_format: TexFormat,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) border: u32,
}

impl WebGLValidator for CommonTexImage2DValidator<'_> {
    type Error = TexImageValidationError;
    type ValidatedOutput = CommonTexImage2DValidatorResult;
    fn validate(self) -> Result<Self::ValidatedOutput, TexImageValidationError> {
        // GL_INVALID_ENUM is generated if target is not GL_TEXTURE_2D,
        // GL_TEXTURE_CUBE_MAP_POSITIVE_X, GL_TEXTURE_CUBE_MAP_NEGATIVE_X,
        // GL_TEXTURE_CUBE_MAP_POSITIVE_Y, GL_TEXTURE_CUBE_MAP_NEGATIVE_Y,
        // GL_TEXTURE_CUBE_MAP_POSITIVE_Z, or GL_TEXTURE_CUBE_MAP_NEGATIVE_Z.
        let target = match TexImageTarget::from_gl_constant(self.target) {
            Some(target) if target.dimensions() == 2 => target,
            _ => {
                self.context.webgl_error(InvalidEnum);
                return Err(TexImageValidationError::InvalidTextureTarget(self.target));
            },
        };

        let limits = self.context.limits();

        let max_size = if target.is_cubic() {
            limits.max_cube_map_tex_size
        } else {
            limits.max_tex_size
        };

        let texture = bound_texture(self.context, target)?;
        // NOTE(xrift): keep the `[texfmt]` diagnostic log for invalid internal
        // formats. Upstream's helper only records the GL error; the log keeps
        // target/size/level context for debugging real-world content.
        let internal_format =
            validate_internal_format(self.context, self.internal_format).inspect_err(|_| {
                log::warn!(
                    "[texfmt] invalid internal_format={:#x} target={:#x} {}x{} level={} (from_gl_constant={:?})",
                    self.internal_format,
                    self.target,
                    self.width,
                    self.height,
                    self.level,
                    TexFormat::from_gl_constant(self.internal_format).map(|f| (
                        format!("{f:?}"),
                        f.required_webgl_version(),
                        f.usable_as_internal()
                    ))
                );
            })?;

        // GL_INVALID_VALUE is generated if target is one of the six cube map 2D
        // image targets and the width and height parameters are not equal.
        if target.is_cubic() && self.width != self.height {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::InvalidCubicTextureDimensions);
        }

        // GL_INVALID_VALUE is generated if level is less than 0.
        if self.level < 0 {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::NegativeLevel);
        }

        // GL_INVALID_VALUE is generated if width or height is less than 0
        if self.width < 0 || self.height < 0 {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::NegativeDimension);
        }

        let width = self.width as u32;
        let height = self.height as u32;
        let level = self.level as u32;

        // GL_INVALID_VALUE is generated if width or height is greater than
        // GL_MAX_TEXTURE_SIZE when target is GL_TEXTURE_2D or
        // GL_MAX_CUBE_MAP_TEXTURE_SIZE when target is not GL_TEXTURE_2D.
        if width > max_size >> level || height > max_size >> level {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::TextureTooBig);
        }

        // GL_INVALID_VALUE is generated if level is greater than zero and the
        // texture is not power of two.
        // This is a WebGL 1.0 (OpenGL ES 2.0) restriction only: WebGL 2.0 allows
        // mipmaps of non-power-of-two textures.
        if self.context.webgl_version() == WebGLVersion::WebGL1 &&
            level > 0 &&
            (!width.is_power_of_two() || !height.is_power_of_two())
        {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::NonPotTexture);
        }

        // GL_INVALID_VALUE may be generated if level is greater than
        // log_2(max), where max is the returned value of GL_MAX_TEXTURE_SIZE
        // when target is GL_TEXTURE_2D or GL_MAX_CUBE_MAP_TEXTURE_SIZE when
        // target is not GL_TEXTURE_2D.
        if level > max_size.ilog2() {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::LevelTooHigh);
        }

        // GL_INVALID_VALUE is generated if border is not 0.
        if self.border != 0 {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::InvalidBorder);
        }

        Ok(CommonTexImage2DValidatorResult {
            texture,
            target,
            level,
            internal_format,
            width,
            height,
            border: self.border as u32,
        })
    }
}

impl<'a> CommonTexImage2DValidator<'a> {
    pub(crate) fn new(
        context: &'a WebGLRenderingContext,
        target: u32,
        level: i32,
        internal_format: u32,
        width: i32,
        height: i32,
        border: i32,
    ) -> Self {
        CommonTexImage2DValidator {
            context,
            target,
            level,
            internal_format,
            width,
            height,
            border,
        }
    }
}

pub(crate) struct TexImage2DValidator<'a> {
    common_validator: CommonTexImage2DValidator<'a>,
    format: u32,
    data_type: u32,
}

impl<'a> TexImage2DValidator<'a> {
    /// TODO: Move data validation logic here.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        context: &'a WebGLRenderingContext,
        target: u32,
        level: i32,
        internal_format: u32,
        width: i32,
        height: i32,
        border: i32,
        format: u32,
        data_type: u32,
    ) -> Self {
        TexImage2DValidator {
            common_validator: CommonTexImage2DValidator::new(
                context,
                target,
                level,
                internal_format,
                width,
                height,
                border,
            ),
            format,
            data_type,
        }
    }
}

/// The validated result of a TexImage2DValidator-validated call.
pub(crate) struct TexImage2DValidatorResult {
    /// NB: width, height and level are already unsigned after validation.
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) level: u32,
    pub(crate) border: u32,
    pub(crate) texture: DomRoot<WebGLTexture>,
    pub(crate) target: TexImageTarget,
    pub(crate) internal_format: TexFormat,
    pub(crate) format: TexFormat,
    pub(crate) data_type: TexDataType,
}

/// TexImage2d validator as per
/// <https://www.khronos.org/opengles/sdk/docs/man/xhtml/glTexImage2D.xml>
impl WebGLValidator for TexImage2DValidator<'_> {
    type ValidatedOutput = TexImage2DValidatorResult;
    type Error = TexImageValidationError;

    fn validate(self) -> Result<Self::ValidatedOutput, TexImageValidationError> {
        let context = self.common_validator.context;
        let CommonTexImage2DValidatorResult {
            texture,
            target,
            level,
            internal_format,
            width,
            height,
            border,
        } = self.common_validator.validate()?;

        // GL_INVALID_ENUM is generated if format or data_type is not an
        // accepted value.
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

        // NOTE: In WebGL2 data type check should be done based on the internal
        // format, but in some functions this validator is called with the
        // regular unsized format as parameter (eg. TexSubImage2D). For now
        // it's left here to avoid duplication.
        //
        // GL_INVALID_OPERATION is generated if type is
        // GL_UNSIGNED_SHORT_4_4_4_4 or GL_UNSIGNED_SHORT_5_5_5_1 and format is
        // not GL_RGBA.
        //
        // GL_INVALID_OPERATION is generated if type is GL_UNSIGNED_SHORT_5_6_5
        // and format is not GL_RGB.
        match data_type {
            TexDataType::UnsignedShort4444 | TexDataType::UnsignedShort5551
                if format != TexFormat::RGBA =>
            {
                context.webgl_error(InvalidOperation);
                return Err(TexImageValidationError::InvalidTypeForFormat);
            },
            TexDataType::UnsignedShort565 if format != TexFormat::RGB => {
                context.webgl_error(InvalidOperation);
                return Err(TexImageValidationError::InvalidTypeForFormat);
            },
            _ => {},
        }

        Ok(TexImage2DValidatorResult {
            width,
            height,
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

pub(crate) struct TexSubImage2DValidator<'a> {
    context: &'a WebGLRenderingContext,
    target: u32,
    level: i32,
    xoffset: i32,
    yoffset: i32,
    width: i32,
    height: i32,
    format: u32,
    data_type: u32,
}

impl<'a> TexSubImage2DValidator<'a> {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        context: &'a WebGLRenderingContext,
        target: u32,
        level: i32,
        xoffset: i32,
        yoffset: i32,
        width: i32,
        height: i32,
        format: u32,
        data_type: u32,
    ) -> Self {
        Self {
            context,
            target,
            level,
            xoffset,
            yoffset,
            width,
            height,
            format,
            data_type,
        }
    }
}

pub(crate) struct TexSubImage2DValidatorResult {
    pub(crate) target: TexImageTarget,
    pub(crate) level: u32,
    pub(crate) xoffset: i32,
    pub(crate) yoffset: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: TexFormat,
    pub(crate) data_type: TexDataType,
}

impl WebGLValidator for TexSubImage2DValidator<'_> {
    type ValidatedOutput = TexSubImage2DValidatorResult;
    type Error = TexImageValidationError;

    fn validate(self) -> Result<Self::ValidatedOutput, TexImageValidationError> {
        let target = match TexImageTarget::from_gl_constant(self.target) {
            Some(target) if target.dimensions() == 2 => target,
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
        if self.xoffset < 0 || self.yoffset < 0 {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::InvalidOffsets);
        }
        if self.width < 0 || self.height < 0 {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::NegativeDimension);
        }

        let level = self.level as u32;
        let width = self.width as u32;
        let height = self.height as u32;

        let limits = self.context.limits();
        let max_size = if target.is_cubic() {
            limits.max_cube_map_tex_size
        } else {
            limits.max_tex_size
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

        validate_sub_image_compatibility(self.context, &image_info, format, data_type)?;

        if (self.xoffset as u32)
            .checked_add(width)
            .is_none_or(|end| end > image_info.width()) ||
            (self.yoffset as u32)
                .checked_add(height)
                .is_none_or(|end| end > image_info.height())
        {
            self.context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::InvalidOffsets);
        }

        Ok(TexSubImage2DValidatorResult {
            target,
            level,
            xoffset: self.xoffset,
            yoffset: self.yoffset,
            width,
            height,
            format,
            data_type,
        })
    }
}

pub(crate) struct CommonCompressedTexImage2DValidator<'a> {
    common_validator: CommonTexImage2DValidator<'a>,
    data_len: usize,
}

impl<'a> CommonCompressedTexImage2DValidator<'a> {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        context: &'a WebGLRenderingContext,
        target: u32,
        level: i32,
        width: i32,
        height: i32,
        border: i32,
        compression_format: u32,
        data_len: usize,
    ) -> Self {
        CommonCompressedTexImage2DValidator {
            common_validator: CommonTexImage2DValidator::new(
                context,
                target,
                level,
                compression_format,
                width,
                height,
                border,
            ),
            data_len,
        }
    }
}

pub(crate) struct CommonCompressedTexImage2DValidatorResult {
    pub(crate) texture: DomRoot<WebGLTexture>,
    pub(crate) target: TexImageTarget,
    pub(crate) level: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) compression: TexCompression,
}

pub(super) fn valid_s3tc_dimension(level: u32, side_length: u32, block_size: u32) -> bool {
    side_length.is_multiple_of(block_size) || (level > 0 && [0, 1, 2].contains(&side_length))
}

fn valid_compressed_data_len(
    data_len: usize,
    width: u32,
    height: u32,
    compression: &TexCompression,
) -> bool {
    let block_width = compression.block_width as u32;
    let block_height = compression.block_height as u32;

    let required_blocks_hor = width.div_ceil(block_width);
    let required_blocks_ver = height.div_ceil(block_height);
    let required_blocks = required_blocks_hor * required_blocks_ver;

    let required_bytes = required_blocks * compression.bytes_per_block as u32;
    data_len == required_bytes as usize
}

fn is_subimage_blockaligned(
    xoffset: u32,
    yoffset: u32,
    width: u32,
    height: u32,
    compression: &TexCompression,
    tex_info: &ImageInfo,
) -> bool {
    let block_width = compression.block_width as u32;
    let block_height = compression.block_height as u32;

    (xoffset.is_multiple_of(block_width) && yoffset.is_multiple_of(block_height)) &&
        (width.is_multiple_of(block_width) || xoffset + width == tex_info.width()) &&
        (height.is_multiple_of(block_height) || yoffset + height == tex_info.height())
}

impl WebGLValidator for CommonCompressedTexImage2DValidator<'_> {
    type Error = TexImageValidationError;
    type ValidatedOutput = CommonCompressedTexImage2DValidatorResult;

    fn validate(self) -> Result<Self::ValidatedOutput, TexImageValidationError> {
        let context = self.common_validator.context;
        let CommonTexImage2DValidatorResult {
            texture,
            target,
            level,
            internal_format,
            width,
            height,
            border: _,
        } = self.common_validator.validate()?;

        // GL_INVALID_ENUM is generated if internalformat is not a supported
        // format returned in GL_COMPRESSED_TEXTURE_FORMATS.
        let compression = context
            .extension_manager()
            .get_tex_compression_format(internal_format.as_gl_constant());
        let compression = match compression {
            Some(compression) => compression,
            None => {
                context.webgl_error(InvalidEnum);
                return Err(TexImageValidationError::InvalidCompressionFormat);
            },
        };

        // GL_INVALID_VALUE is generated if imageSize is not consistent with the
        // format, dimensions, and contents of the specified compressed image data.
        if !valid_compressed_data_len(self.data_len, width, height, &compression) {
            context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::TextureFormatMismatch);
        }

        Ok(CommonCompressedTexImage2DValidatorResult {
            texture,
            target,
            level,
            width,
            height,
            compression,
        })
    }
}

pub(crate) struct CompressedTexImage2DValidator<'a> {
    compression_validator: CommonCompressedTexImage2DValidator<'a>,
}

impl<'a> CompressedTexImage2DValidator<'a> {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        context: &'a WebGLRenderingContext,
        target: u32,
        level: i32,
        width: i32,
        height: i32,
        border: i32,
        compression_format: u32,
        data_len: usize,
    ) -> Self {
        CompressedTexImage2DValidator {
            compression_validator: CommonCompressedTexImage2DValidator::new(
                context,
                target,
                level,
                width,
                height,
                border,
                compression_format,
                data_len,
            ),
        }
    }
}

impl WebGLValidator for CompressedTexImage2DValidator<'_> {
    type Error = TexImageValidationError;
    type ValidatedOutput = CommonCompressedTexImage2DValidatorResult;

    fn validate(self) -> Result<Self::ValidatedOutput, TexImageValidationError> {
        let context = self.compression_validator.common_validator.context;
        let CommonCompressedTexImage2DValidatorResult {
            texture,
            target,
            level,
            width,
            height,
            compression,
        } = self.compression_validator.validate()?;

        // GL_INVALID_OPERATION is generated if parameter combinations are not
        // supported by the specific compressed internal format as specified
        // in the specific texture compression extension.
        let compression_valid = match compression.validation {
            TexCompressionValidation::S3TC => {
                let valid_width =
                    valid_s3tc_dimension(level, width, compression.block_width as u32);
                let valid_height =
                    valid_s3tc_dimension(level, height, compression.block_height as u32);
                valid_width && valid_height
            },
            TexCompressionValidation::None => true,
        };
        if !compression_valid {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::TextureFormatMismatch);
        }

        Ok(CommonCompressedTexImage2DValidatorResult {
            texture,
            target,
            level,
            width,
            height,
            compression,
        })
    }
}

pub(crate) struct CompressedTexSubImage2DValidator<'a> {
    compression_validator: CommonCompressedTexImage2DValidator<'a>,
    xoffset: i32,
    yoffset: i32,
}

impl<'a> CompressedTexSubImage2DValidator<'a> {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        context: &'a WebGLRenderingContext,
        target: u32,
        level: i32,
        xoffset: i32,
        yoffset: i32,
        width: i32,
        height: i32,
        compression_format: u32,
        data_len: usize,
    ) -> Self {
        CompressedTexSubImage2DValidator {
            compression_validator: CommonCompressedTexImage2DValidator::new(
                context,
                target,
                level,
                width,
                height,
                0,
                compression_format,
                data_len,
            ),
            xoffset,
            yoffset,
        }
    }
}

impl WebGLValidator for CompressedTexSubImage2DValidator<'_> {
    type Error = TexImageValidationError;
    type ValidatedOutput = CommonCompressedTexImage2DValidatorResult;

    fn validate(self) -> Result<Self::ValidatedOutput, TexImageValidationError> {
        let context = self.compression_validator.common_validator.context;
        let CommonCompressedTexImage2DValidatorResult {
            texture,
            target,
            level,
            width,
            height,
            compression,
        } = self.compression_validator.validate()?;

        // GL_INVALID_OPERATION is generated if no base image has been defined
        // for this texture target and level via compressedTexImage2D.
        let Some(tex_info) = texture.image_info_for_target(&target, level) else {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::MissingBaseTexture);
        };

        // GL_INVALID_VALUE is generated if:
        //   - xoffset or yoffset is less than 0
        //   - x offset plus the width is greater than the texture width
        //   - y offset plus the height is greater than the texture height
        if self.xoffset < 0 ||
            (self.xoffset as u32 + width) > tex_info.width() ||
            self.yoffset < 0 ||
            (self.yoffset as u32 + height) > tex_info.height()
        {
            context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::InvalidOffsets);
        }

        // GL_INVALID_OPERATION is generated if format does not match
        // internal_format.
        if compression.format != tex_info.internal_format() {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::TextureFormatMismatch);
        }

        // GL_INVALID_OPERATION is generated if parameter combinations are not
        // supported by the specific compressed internal format as specified
        // in the specific texture compression extension.
        let compression_valid = match compression.validation {
            TexCompressionValidation::S3TC => is_subimage_blockaligned(
                self.xoffset as u32,
                self.yoffset as u32,
                width,
                height,
                &compression,
                &tex_info,
            ),
            TexCompressionValidation::None => true,
        };
        if !compression_valid {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::TextureFormatMismatch);
        }

        Ok(CommonCompressedTexImage2DValidatorResult {
            texture,
            target,
            level,
            width,
            height,
            compression,
        })
    }
}

pub(crate) struct TexStorageValidator<'a> {
    context: &'a WebGLRenderingContext,
    dimensions: u8,
    target: u32,
    levels: i32,
    internal_format: u32,
    width: i32,
    height: i32,
    depth: i32,
}

pub(crate) struct TexStorageValidatorResult {
    pub(crate) texture: DomRoot<WebGLTexture>,
    pub(crate) target: TexImageTarget,
    pub(crate) levels: u32,
    pub(crate) internal_format: TexFormat,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) depth: u32,
}

impl<'a> TexStorageValidator<'a> {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        context: &'a WebGLRenderingContext,
        dimensions: u8,
        target: u32,
        levels: i32,
        internal_format: u32,
        width: i32,
        height: i32,
        depth: i32,
    ) -> Self {
        TexStorageValidator {
            context,
            dimensions,
            target,
            levels,
            internal_format,
            width,
            height,
            depth,
        }
    }
}

impl WebGLValidator for TexStorageValidator<'_> {
    type Error = TexImageValidationError;
    type ValidatedOutput = TexStorageValidatorResult;

    fn validate(self) -> Result<Self::ValidatedOutput, TexImageValidationError> {
        let context = self.context;

        // Cube map faces are image targets, not storage targets.
        let target = match TexImageTarget::from_gl_constant(self.target) {
            Some(
                target @ (TexImageTarget::Texture2D |
                TexImageTarget::CubeMap |
                TexImageTarget::Texture3D |
                TexImageTarget::Texture2DArray),
            ) if target.dimensions() == self.dimensions => target,
            _ => {
                context.webgl_error(InvalidEnum);
                return Err(TexImageValidationError::InvalidTextureTarget(self.target));
            },
        };

        let texture = bound_texture(context, target)?;
        if texture.target().is_none() {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::TextureTargetNotBound(self.target));
        }
        if texture.is_immutable() {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::ImmutableTexture);
        }

        // NOTE(xrift): keep the `[texfmt]` diagnostic log for invalid internal
        // formats (see CommonTexImage2DValidator above).
        let internal_format =
            validate_internal_format(context, self.internal_format).inspect_err(|_| {
                log::warn!(
                    "[texfmt] invalid storage internal_format={:#x} target={:#x} {}x{}x{} levels={} (from_gl_constant={:?})",
                    self.internal_format,
                    self.target,
                    self.width,
                    self.height,
                    self.depth,
                    self.levels,
                    TexFormat::from_gl_constant(self.internal_format).map(|f| (
                        format!("{f:?}"),
                        f.required_webgl_version(),
                        f.usable_as_internal()
                    ))
                );
            })?;
        if !internal_format.is_sized() {
            context.webgl_error(InvalidEnum);
            return Err(TexImageValidationError::InvalidTextureFormat);
        }
        // Compressed formats have no 3D layout, only 2D arrays of compressed images.
        if target == TexImageTarget::Texture3D && internal_format.is_compressed() {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::InvalidTextureFormat);
        }

        if self.levels < 1 {
            context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::LevelTooLow);
        }
        if self.width < 1 || self.height < 1 {
            context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::NegativeDimension);
        }
        if self.depth < 1 {
            context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::DepthTooLow);
        }
        let levels = self.levels as u32;
        let width = self.width as u32;
        let height = self.height as u32;
        let depth = self.depth as u32;

        if target.is_cubic() && width != height {
            context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::InvalidCubicTextureDimensions);
        }

        // Largest width and height, and largest depth, of the base level.
        let limits = context.limits();
        let (max_size, max_depth) = match target {
            TexImageTarget::Texture3D => (limits.max_3d_tex_size, limits.max_3d_tex_size),
            TexImageTarget::Texture2DArray => {
                (limits.max_tex_size, limits.max_array_texture_layers)
            },
            TexImageTarget::CubeMap => (limits.max_cube_map_tex_size, 1),
            _ => (limits.max_tex_size, 1),
        };
        if width > max_size || height > max_size || depth > max_depth {
            context.webgl_error(InvalidValue);
            return Err(TexImageValidationError::TextureTooBig);
        }

        // Array layers are not mipmapped, so depth bounds the chain of a 3D texture only.
        let max_extent = match target {
            TexImageTarget::Texture3D => width.max(height).max(depth),
            _ => width.max(height),
        };
        if levels > max_extent.ilog2() + 1 {
            context.webgl_error(InvalidOperation);
            return Err(TexImageValidationError::LevelTooHigh);
        }

        Ok(TexStorageValidatorResult {
            texture,
            target,
            levels,
            internal_format,
            width,
            height,
            depth,
        })
    }
}
