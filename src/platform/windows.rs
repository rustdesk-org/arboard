/*
SPDX-License-Identifier: Apache-2.0 OR MIT

Copyright 2022 The Arboard contributors

The project to which this file belongs is licensed under either of
the Apache 2.0 or the MIT license at the licensee's choice. The terms
and conditions of the chosen license apply to this file.
*/

use crate::{
	common::{into_unknown, private, Error, ImageData, ImageRgba},
	ClipboardData, ClipboardFormat,
};
use clipboard_win::{formats::Html, options, Getter};
use std::{borrow::Cow, marker::PhantomData, thread, time::Duration};
use windows_sys::Win32::Foundation::{
	ERROR_CLIPBOARD_NOT_OPEN, ERROR_IO_INCOMPLETE, ERROR_NOT_FOUND, ERROR_SUCCESS,
};

const CFSTR_MIME_RICHTEXT: &str = "text/richtext";
const CFSTR_MIME_PNG: &str = "image/png";
const CFSTR_WIN_PNG: &str = "PNG";
const CFSTR_MIME_SVG_XML: &str = "image/svg+xml";

// If there're multiple threads or processes trying to access the clipboard at the same time,
// the previous clipboard owner will fail to access the clipboard.
// This is a common issue on Windows, so we just return `ClipboardOccupied` in this case.
// The user can retry the operation later.
#[inline]
fn last_error(msg: &str) -> Error {
	let last_err = std::io::Error::last_os_error();
	let raw_os_error = last_err.raw_os_error().unwrap_or(ERROR_SUCCESS as _);
	if raw_os_error == ERROR_CLIPBOARD_NOT_OPEN as _ || raw_os_error == ERROR_IO_INCOMPLETE as _ {
		Error::ClipboardOccupied
	} else if raw_os_error == ERROR_NOT_FOUND as _ {
		Error::ContentNotAvailable
	} else {
		into_unknown(msg, last_err)
	}
}

#[inline]
fn map_error_code(msg: &str, error_code: clipboard_win::ErrorCode) -> Error {
	let raw_code = error_code.raw_code();
	if raw_code == ERROR_CLIPBOARD_NOT_OPEN as _ || raw_code == ERROR_IO_INCOMPLETE as _ {
		Error::ClipboardOccupied
	} else if raw_code == ERROR_NOT_FOUND as _ {
		Error::ContentNotAvailable
	} else {
		into_unknown(msg, error_code)
	}
}

mod image_data {
	use super::*;
	use crate::common::ScopeGuard;
	use image::{
		codecs::png::{PngDecoder, PngEncoder},
		ExtendedColorType, ImageDecoder, ImageEncoder,
	};
	use std::{convert::TryInto, ffi::c_void, io, mem::size_of, ptr::copy_nonoverlapping};
	use windows_sys::Win32::{
		Foundation::HGLOBAL,
		Graphics::Gdi::{
			CreateDIBitmap, DeleteObject, GetDC, GetDIBits, ReleaseDC, BITMAPINFO,
			BITMAPINFOHEADER, BITMAPV5HEADER, BI_BITFIELDS, BI_RGB, CBM_INIT, DIB_RGB_COLORS,
			HBITMAP, HDC, LCS_GM_IMAGES, RGBQUAD,
		},
		System::{
			DataExchange::SetClipboardData,
			Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GHND},
			Ole::CF_DIBV5,
		},
	};

	unsafe fn global_unlock_checked(hdata: isize) {
		// If the memory object is unlocked after decrementing the lock count, the function
		// returns zero and GetLastError returns NO_ERROR. If it fails, the return value is
		// zero and GetLastError returns a value other than NO_ERROR.
		if GlobalUnlock(hdata) == 0 {
			let err = io::Error::last_os_error();
			if err.raw_os_error() != Some(0) {
				log::error!("Failed calling GlobalUnlock when writing data: {}", err);
			}
		}
	}

	pub(super) fn add_cf_dibv5(image: ImageRgba) -> Result<(), Error> {
		// This constant is missing in windows-rs
		// https://github.com/microsoft/windows-rs/issues/2711
		#[allow(non_upper_case_globals)]
		const LCS_sRGB: u32 = 0x7352_4742;

		let header_size = size_of::<BITMAPV5HEADER>();
		let header = BITMAPV5HEADER {
			bV5Size: header_size as u32,
			bV5Width: image.width as i32,
			bV5Height: image.height as i32,
			bV5Planes: 1,
			bV5BitCount: 32,
			bV5Compression: BI_BITFIELDS,
			bV5SizeImage: (4 * image.width * image.height) as u32,
			bV5XPelsPerMeter: 0,
			bV5YPelsPerMeter: 0,
			bV5ClrUsed: 0,
			bV5ClrImportant: 0,
			bV5RedMask: 0x00ff0000,
			bV5GreenMask: 0x0000ff00,
			bV5BlueMask: 0x000000ff,
			bV5AlphaMask: 0xff000000,
			bV5CSType: LCS_sRGB,
			// SAFETY: Windows ignores this field because `bV5CSType` is not set to `LCS_CALIBRATED_RGB`.
			bV5Endpoints: unsafe { std::mem::zeroed() },
			bV5GammaRed: 0,
			bV5GammaGreen: 0,
			bV5GammaBlue: 0,
			bV5Intent: LCS_GM_IMAGES as u32, // I'm not sure about this.
			bV5ProfileData: 0,
			bV5ProfileSize: 0,
			bV5Reserved: 0,
		};

		// In theory we don't need to flip the image because we could just specify
		// a negative height in the header, which according to the documentation, indicates that the
		// image rows are in top-to-bottom order. HOWEVER: MS Word (and WordPad) cannot paste an image
		// that has a negative height in its header.
		let image = flip_v(image);

		let data_size = header_size + image.bytes.len();
		let hdata = unsafe { global_alloc(data_size)? };
		unsafe {
			let data_ptr = global_lock(hdata)?;
			let _unlock = ScopeGuard::new(|| global_unlock_checked(hdata));

			copy_nonoverlapping::<u8>((&header) as *const _ as *const u8, data_ptr, header_size);

			// Not using the `add` function, because that has a restriction, that the result cannot overflow isize
			let pixels_dst = (data_ptr as usize + header_size) as *mut u8;
			copy_nonoverlapping::<u8>(image.bytes.as_ptr(), pixels_dst, image.bytes.len());

			let dst_pixels_slice = std::slice::from_raw_parts_mut(pixels_dst, image.bytes.len());

			// If the non-allocating version of the function failed, we need to assign the new bytes to
			// the global allocation.
			if let Cow::Owned(new_pixels) = rgba_to_win(dst_pixels_slice) {
				// SAFETY: `data_ptr` is valid to write to and has no outstanding mutable borrows, and
				// `new_pixels` will be the same length as the original bytes.
				copy_nonoverlapping::<u8>(new_pixels.as_ptr(), data_ptr, new_pixels.len())
			}
		}

		if unsafe { SetClipboardData(CF_DIBV5 as u32, hdata as _) } == 0 {
			unsafe { DeleteObject(hdata as _) };
			Err(last_error("SetClipboardData failed with error"))
		} else {
			Ok(())
		}
	}

	pub(super) fn add_png_file_from_rgba(image: &ImageRgba) -> Result<(), Error> {
		// Try encoding the image as PNG.
		let mut buf = Vec::new();
		let encoder = PngEncoder::new(&mut buf);
		encoder
			.write_image(
				&image.bytes,
				image.width as u32,
				image.height as u32,
				ExtendedColorType::Rgba8,
			)
			.map_err(|e| into_unknown("failed to write png from rgba", e))?;
		// Some screenshot tools leave every alpha byte 0, and RustDesk before 1.4.8 sends that
		// on. Apps that read the native "PNG" first would paste it blank, so leave them the bitmap.
		if image.bytes.chunks_exact(4).all(|pixel| pixel[3] == 0) {
			return add_png_file_format(CFSTR_MIME_PNG, &buf);
		}
		add_png_file(&buf)
	}

	pub(super) fn add_png_file(buf: &[u8]) -> Result<(), Error> {
		// Windows apps such as Office, Chromium and Qt look for the registered "PNG" format.
		add_png_file_format(CFSTR_WIN_PNG, buf)?;
		add_png_file_format(CFSTR_MIME_PNG, buf)
	}

	/// Adds CF_DIBV5 decoded from `buf`, so apps that only paste bitmaps get the image too.
	/// Windows synthesizes CF_DIB and CF_BITMAP from it.
	pub(super) fn add_cf_dibv5_from_png(buf: &[u8]) -> Result<(), Error> {
		// The PNG may come from a peer, and a few KB can declare a huge image. Bound decoding the
		// way RustDesk bounds a peer's RGBA data. The width limit is checked on the header,
		// before the decoder sizes its row buffers from it.
		const MAX_BYTES: u64 = 256 * 1024 * 1024;
		let mut limits = image::io::Limits::default();
		limits.max_alloc = Some(MAX_BYTES);
		limits.max_image_width = Some(32 * 1024);
		let decoder = PngDecoder::with_limits(io::Cursor::new(buf), limits)
			.map_err(|e| into_unknown("failed to read png", e))?;
		let (width, height) = decoder.dimensions();
		if width == 0
			|| height == 0
			|| decoder.total_bytes() > MAX_BYTES
			|| u64::from(width) * u64::from(height) > MAX_BYTES / 4
		{
			return Err(Error::unknown(format!(
				"png of {width}x{height} is not added as CF_DIBV5"
			)));
		}
		let image = image::DynamicImage::from_decoder(decoder)
			.map_err(|e| into_unknown("failed to decode png", e))?
			.into_rgba8();
		let (width, height) = image.dimensions();
		add_cf_dibv5(ImageRgba {
			width: width as usize,
			height: height as usize,
			bytes: Cow::Owned(image.into_raw()),
		})
	}

	pub(super) fn add_png_file_format(format_name: &str, buf: &[u8]) -> Result<(), Error> {
		let format_id = register_format_(format_name)?;

		let data_size = buf.len();
		let hdata = unsafe { global_alloc(data_size)? };

		unsafe {
			let pixels_dst = global_lock(hdata)?;
			copy_nonoverlapping::<u8>(buf.as_ptr(), pixels_dst, data_size);
			global_unlock_checked(hdata);
		}

		if unsafe { SetClipboardData(format_id, hdata as _) } == 0 {
			unsafe { DeleteObject(hdata as _) };
			Err(last_error("SetClipboardData failed with error"))
		} else {
			Ok(())
		}
	}

	unsafe fn global_alloc(bytes: usize) -> Result<HGLOBAL, Error> {
		let hdata = GlobalAlloc(GHND, bytes);
		if hdata == 0 {
			Err(last_error("Could not allocate global memory object"))
		} else {
			Ok(hdata)
		}
	}

	unsafe fn global_lock(hmem: HGLOBAL) -> Result<*mut u8, Error> {
		let data_ptr = GlobalLock(hmem) as *mut u8;
		if data_ptr.is_null() {
			Err(last_error("Could not lock the global memory object"))
		} else {
			Ok(data_ptr)
		}
	}

	pub(super) fn read_cf_dibv5(dibv5: &[u8]) -> Result<ImageData<'static>, Error> {
		// The DIBV5 format is a BITMAPV5HEADER followed by the pixel data according to
		// https://docs.microsoft.com/en-us/windows/win32/dataxchg/standard-clipboard-formats

		// These constants are missing in windows-rs
		const PROFILE_EMBEDDED: u32 = 0x4D42_4544;
		const PROFILE_LINKED: u32 = 0x4C49_4E4B;

		// so first let's get a pointer to the header
		let header_size = size_of::<BITMAPV5HEADER>();
		if dibv5.len() < header_size {
			return Err(Error::unknown("When reading the DIBV5 data, it contained fewer bytes than the BITMAPV5HEADER size. This is invalid."));
		}
		let header = unsafe { &*(dibv5.as_ptr() as *const BITMAPV5HEADER) };

		let has_profile =
			header.bV5CSType == PROFILE_LINKED || header.bV5CSType == PROFILE_EMBEDDED;

		let pixel_data_start = if has_profile {
			header.bV5ProfileData as isize + header.bV5ProfileSize as isize
		} else {
			let start = header_size
				.saturating_add(appended_bitfield_mask_len(header, dibv5))
				.saturating_add(color_table_len(header));
			isize::try_from(start).unwrap_or(isize::MAX)
		};

		if !dibv5_holds_declared_data(header, pixel_data_start, dibv5.len()) {
			return Err(Error::unknown(
				"When reading the DIBV5 data, its header did not match the data the clipboard held.",
			));
		}

		unsafe {
			let image_bytes = dibv5.as_ptr().offset(pixel_data_start) as *const _;
			let hdc = get_screen_device_context()?;
			let _release_dc = ScopeGuard::new(|| {
				ReleaseDC(0, hdc);
			});
			let hbitmap = create_bitmap_from_dib(hdc, header as _, image_bytes)?;
			let _delete_bitmap = ScopeGuard::new(|| {
				DeleteObject(hbitmap);
			});
			// Now extract the pixels in a desired format
			let w = header.bV5Width;
			let h = header.bV5Height.abs();
			let result_size = w as usize * h as usize * 4;

			let mut result_bytes = Vec::<u8>::with_capacity(result_size);

			let mut output_header = BITMAPINFO {
				bmiColors: [RGBQUAD { rgbRed: 0, rgbGreen: 0, rgbBlue: 0, rgbReserved: 0 }],
				bmiHeader: BITMAPINFOHEADER {
					biSize: size_of::<BITMAPINFOHEADER>() as u32,
					biWidth: w,
					biHeight: -h,
					biBitCount: 32,
					biPlanes: 1,
					biCompression: BI_RGB as u32,
					biSizeImage: 0,
					biXPelsPerMeter: 0,
					biYPelsPerMeter: 0,
					biClrUsed: 0,
					biClrImportant: 0,
				},
			};

			let lines = convert_bitmap_to_rgb(
				hdc,
				hbitmap,
				h as _,
				result_bytes.as_mut_ptr() as _,
				&mut output_header as _,
			)?;
			let read_len = lines as usize * w as usize * 4;
			assert!(
				read_len <= result_bytes.capacity(),
				"Segmentation fault. Read more bytes than allocated to pixel buffer",
			);
			result_bytes.set_len(read_len);

			let mut result_bytes = win_to_rgba(&mut result_bytes);
			repair_missing_alpha(&mut result_bytes, dibv5_alpha_format(header));

			let result = ImageData::rgba(w as _, h as _, Cow::Owned(result_bytes));
			Ok(result)
		}
	}

	/// Length of the colour table between the header and the pixel data. A bitmap of 1 to 8 bits
	/// per pixel has `bV5ClrUsed` entries, or all `2^bV5BitCount` when that is 0. Other bitmaps
	/// have a table only when `bV5ClrUsed` is set. Windows' own `CF_DIBV5` conversion reads the
	/// pixels of a `BI_BITFIELDS` bitmap without skipping a table, so none is counted for it.
	fn color_table_len(header: &BITMAPV5HEADER) -> usize {
		if header.bV5Compression == BI_BITFIELDS {
			return 0;
		}
		let colors = match header.bV5ClrUsed as usize {
			0 if (1..=8).contains(&header.bV5BitCount) => 1 << header.bV5BitCount,
			n => n,
		};
		colors.saturating_mul(size_of::<RGBQUAD>())
	}

	/// Whether `header` can be sized here and `len` bytes hold everything `CreateDIBitmap` reads for
	/// it: the header with its colour table, and the pixel rows from `pixel_data_start`. Clipboard
	/// data comes from other processes, and Windows does not check it against its header.
	fn dibv5_holds_declared_data(
		header: &BITMAPV5HEADER,
		pixel_data_start: isize,
		len: usize,
	) -> bool {
		use windows_sys::Win32::Graphics::Gdi::{BI_JPEG, BI_PNG, BI_RLE4, BI_RLE8};

		// Without a profile the pixel offset is counted from the end of a full BITMAPV5HEADER, and
		// GDI reads a 12-byte BITMAPCOREHEADER's fields at other offsets. Every DIB has exactly one
		// plane.
		if (header.bV5Size as usize) < size_of::<BITMAPV5HEADER>() || header.bV5Planes != 1 {
			return false;
		}
		let bit_count = usize::from(header.bV5BitCount);
		let colors = match header.bV5ClrUsed as usize {
			0 if bit_count <= 8 => 1 << bit_count,
			n => n,
		};
		let info_len = colors
			.checked_mul(size_of::<RGBQUAD>())
			.and_then(|n| n.checked_add(header.bV5Size as usize));
		let pixels_len = match header.bV5Compression {
			BI_RGB | BI_BITFIELDS => {
				// Each row of a DIB is padded out to a 4-byte boundary.
				let row_bits = (header.bV5Width.unsigned_abs() as usize).checked_mul(bit_count);
				let stride =
					row_bits.and_then(|bits| bits.checked_add(31)).map(|bits| bits / 32 * 4);
				stride
					.and_then(|stride| stride.checked_mul(header.bV5Height.unsigned_abs() as usize))
			}
			// Only uncompressed bitmaps may leave the size at 0.
			BI_RLE8 | BI_RLE4 | BI_JPEG | BI_PNG if header.bV5SizeImage != 0 => {
				Some(header.bV5SizeImage as usize)
			}
			_ => None,
		};
		let pixels_end = usize::try_from(pixel_data_start)
			.ok()
			.zip(pixels_len)
			.and_then(|(start, pixels_len)| start.checked_add(pixels_len));
		matches!((info_len, pixels_end), (Some(info_len), Some(end)) if info_len <= len && end <= len)
	}

	#[derive(Clone, Copy, Debug, Eq, PartialEq)]
	enum Dibv5AlphaFormat {
		Present,
		Missing,
		Unknown,
	}

	/// Length of a `BI_BITFIELDS` colour-mask block appended *after* the
	/// header, or 0 when the pixel data follows the header directly.
	///
	/// `BITMAPV5HEADER` already carries the masks as `bV5RedMask`,
	/// `bV5GreenMask` and `bV5BlueMask`, so per the spec pixel data begins at
	/// `bV5Size`. Windows' own `CF_DIB` -> `CF_DIBV5` synthesis nevertheless
	/// emits the three masks again between the header and the pixels, so any
	/// image placed on the clipboard as a plain `DataFormats.Bitmap` (which is
	/// what most Windows applications do) arrives in that layout. Reading such
	/// a blob at `bV5Size` starts 12 bytes early; at 32bpp that is exactly 3
	/// pixels, which shifts the whole image and wraps each row's last three
	/// columns onto the left edge of the next one.
	///
	/// The mask block is only skipped when the buffer is large enough to hold
	/// it in addition to a full image and the 12 bytes after the header repeat
	/// the header's masks, so producers that follow the spec keep working. The
	/// length alone is not enough: the clipboard block can be larger than the
	/// image (`GlobalSize` may exceed the requested size).
	fn appended_bitfield_mask_len(header: &BITMAPV5HEADER, dibv5: &[u8]) -> usize {
		const MASK_LEN: usize = 3 * size_of::<u32>();

		if header.bV5Compression != BI_BITFIELDS {
			return 0;
		}

		let width = header.bV5Width.unsigned_abs() as usize;
		let height = header.bV5Height.unsigned_abs() as usize;
		let bit_count = header.bV5BitCount as usize;

		// Each row of a DIB is padded out to a 4-byte boundary.
		let Some(row_bits) = width.checked_mul(bit_count) else {
			return 0;
		};
		let stride = (row_bits.saturating_add(31) / 32) * 4;
		let Some(pixels_len) = stride.checked_mul(height) else {
			return 0;
		};

		let header_size = size_of::<BITMAPV5HEADER>();
		let needed = header_size.checked_add(MASK_LEN).and_then(|n| n.checked_add(pixels_len));
		let appended = match needed {
			Some(needed) if dibv5.len() >= needed => &dibv5[header_size..header_size + MASK_LEN],
			_ => return 0,
		};

		let masks = [header.bV5RedMask, header.bV5GreenMask, header.bV5BlueMask];
		if appended.chunks_exact(4).zip(masks).all(|(bytes, mask)| bytes == mask.to_le_bytes()) {
			MASK_LEN
		} else {
			0
		}
	}

	fn dibv5_alpha_format(header: &BITMAPV5HEADER) -> Dibv5AlphaFormat {
		// Some applications set bV5AlphaMask even with BI_RGB, despite the docs
		// saying the high byte is unused for BI_RGB. Preserve alpha whenever the
		// producer explicitly provides an alpha mask. Firefox sets one even on 24-bit
		// bitmaps, which have no alpha byte.
		if header.bV5AlphaMask != 0 && header.bV5BitCount == 32 {
			return Dibv5AlphaFormat::Present;
		}

		match header.bV5Compression {
			BI_RGB | BI_BITFIELDS => Dibv5AlphaFormat::Missing,
			_ => Dibv5AlphaFormat::Unknown,
		}
	}

	fn repair_missing_alpha(bytes: &mut [u8], alpha_format: Dibv5AlphaFormat) -> bool {
		match alpha_format {
			Dibv5AlphaFormat::Present => false,
			Dibv5AlphaFormat::Missing => set_alpha_opaque(bytes),
			Dibv5AlphaFormat::Unknown => repair_missing_alpha_if_opaque_rgb(bytes),
		}
	}

	fn set_alpha_opaque(bytes: &mut [u8]) -> bool {
		debug_assert_eq!(bytes.len() % 4, 0);

		let mut changed = false;
		for pixel in bytes.chunks_exact_mut(4) {
			changed |= pixel[3] != 255;
			pixel[3] = 255;
		}

		changed
	}

	/// Some Windows screenshot tools put 32-bit DIB data on the clipboard with
	/// the alpha byte left as zero for every pixel even though the RGB channels
	/// contain the visible screenshot. Use this only when the DIBV5 header does
	/// not tell us whether the alpha channel is present.
	fn repair_missing_alpha_if_opaque_rgb(bytes: &mut [u8]) -> bool {
		debug_assert_eq!(bytes.len() % 4, 0);

		let mut has_rgb_content = false;
		let mut has_alpha_content = false;

		for pixel in bytes.chunks_exact(4) {
			has_rgb_content |= pixel[0] != 0 || pixel[1] != 0 || pixel[2] != 0;
			has_alpha_content |= pixel[3] != 0;

			if has_rgb_content && has_alpha_content {
				return false;
			}
		}

		if has_rgb_content && !has_alpha_content {
			for pixel in bytes.chunks_exact_mut(4) {
				pixel[3] = 255;
			}
			true
		} else {
			false
		}
	}

	fn get_screen_device_context() -> Result<HDC, Error> {
		// SAFETY: Calling `GetDC` with `NULL` is safe.
		let hdc = unsafe { GetDC(0) };
		if hdc == 0 {
			Err(Error::unknown("Failed to get the device context. GetDC returned null"))
		} else {
			Ok(hdc)
		}
	}

	unsafe fn create_bitmap_from_dib(
		hdc: HDC,
		header: *const BITMAPV5HEADER,
		image_bytes: *const c_void,
	) -> Result<HBITMAP, Error> {
		let hbitmap = CreateDIBitmap(
			hdc,
			header as _,
			CBM_INIT as u32,
			image_bytes,
			header as _,
			DIB_RGB_COLORS,
		);
		if hbitmap == 0 {
			Err(Error::unknown(
				"Failed to create the HBITMAP while reading DIBV5. CreateDIBitmap returned null",
			))
		} else {
			Ok(hbitmap)
		}
	}

	/// Copies the bitmap image into given buffer with DIB RGB format and
	/// returns the number of scan lines copied from the bitmap.
	unsafe fn convert_bitmap_to_rgb(
		hdc: HDC,
		hbitmap: HBITMAP,
		lines: u32,
		dst: *mut c_void,
		header: *mut BITMAPINFO,
	) -> Result<i32, Error> {
		let lines = GetDIBits(hdc, hbitmap, 0, lines, dst, header, DIB_RGB_COLORS);
		if lines == 0 {
			Err(Error::unknown("Could not get the bitmap bits, GetDIBits returned 0"))
		} else {
			Ok(lines)
		}
	}

	/// Converts the RGBA (u8) pixel data into the bitmap-native ARGB (u32)
	/// format in-place.
	///
	/// Safety: the `bytes` slice must have a length that's a multiple of 4
	#[allow(clippy::identity_op, clippy::erasing_op)]
	#[must_use]
	pub(super) unsafe fn rgba_to_win(bytes: &mut [u8]) -> Cow<'_, [u8]> {
		// Check safety invariants to catch obvious bugs.
		debug_assert_eq!(bytes.len() % 4, 0);

		let mut u32pixels_buffer = convert_bytes_to_u32s(bytes);
		let u32pixels = match u32pixels_buffer {
			ImageDataCow::Borrowed(ref mut b) => b,
			ImageDataCow::Owned(ref mut b) => b.as_mut_slice(),
		};

		for p in u32pixels.iter_mut() {
			let [mut r, mut g, mut b, mut a] = p.to_ne_bytes().map(u32::from);
			r <<= 2 * 8;
			g <<= 1 * 8;
			b <<= 0 * 8;
			a <<= 3 * 8;

			*p = r | g | b | a;
		}

		match u32pixels_buffer {
			ImageDataCow::Borrowed(_) => Cow::Borrowed(bytes),
			ImageDataCow::Owned(bytes) => {
				Cow::Owned(bytes.into_iter().flat_map(|b| b.to_ne_bytes()).collect())
			}
		}
	}

	/// Vertically flips the image pixels in memory
	fn flip_v(image: ImageRgba) -> ImageRgba<'static> {
		let w = image.width;
		let h = image.height;

		let mut bytes = image.bytes.into_owned();

		let rowsize = w * 4; // each pixel is 4 bytes
		let mut tmp_a = vec![0; rowsize];
		// I believe this could be done safely with `as_chunks_mut`, but that's not stable yet
		for a_row_id in 0..(h / 2) {
			let b_row_id = h - a_row_id - 1;

			// swap rows `first_id` and `second_id`
			let a_byte_start = a_row_id * rowsize;
			let a_byte_end = a_byte_start + rowsize;
			let b_byte_start = b_row_id * rowsize;
			let b_byte_end = b_byte_start + rowsize;
			tmp_a.copy_from_slice(&bytes[a_byte_start..a_byte_end]);
			bytes.copy_within(b_byte_start..b_byte_end, a_byte_start);
			bytes[b_byte_start..b_byte_end].copy_from_slice(&tmp_a);
		}

		ImageRgba { width: image.width, height: image.height, bytes: bytes.into() }
	}

	/// Converts the ARGB (u32) pixel data into the RGBA (u8) format in-place
	///
	/// Safety: the `bytes` slice must have a length that's a multiple of 4
	#[allow(clippy::identity_op, clippy::erasing_op)]
	#[must_use]
	pub(super) unsafe fn win_to_rgba(bytes: &mut [u8]) -> Vec<u8> {
		// Check safety invariants to catch obvious bugs.
		debug_assert_eq!(bytes.len() % 4, 0);

		let mut u32pixels_buffer = convert_bytes_to_u32s(bytes);
		let u32pixels = match u32pixels_buffer {
			ImageDataCow::Borrowed(ref mut b) => b,
			ImageDataCow::Owned(ref mut b) => b.as_mut_slice(),
		};

		for p in u32pixels {
			let mut bytes = p.to_ne_bytes();
			bytes[0] = (*p >> (2 * 8)) as u8;
			bytes[1] = (*p >> (1 * 8)) as u8;
			bytes[2] = (*p >> (0 * 8)) as u8;
			bytes[3] = (*p >> (3 * 8)) as u8;
			*p = u32::from_ne_bytes(bytes);
		}

		match u32pixels_buffer {
			ImageDataCow::Borrowed(_) => bytes.to_vec(),
			ImageDataCow::Owned(bytes) => bytes.into_iter().flat_map(|b| b.to_ne_bytes()).collect(),
		}
	}

	// XXX: std's Cow is not usable here because it does not allow mutably
	// borrowing data.
	enum ImageDataCow<'a> {
		Borrowed(&'a mut [u32]),
		Owned(Vec<u32>),
	}

	/// Safety: the `bytes` slice must have a length that's a multiple of 4
	unsafe fn convert_bytes_to_u32s(bytes: &mut [u8]) -> ImageDataCow<'_> {
		// When the correct conditions are upheld, `std` should return everything in the well-aligned slice.
		let (prefix, _, suffix) = bytes.align_to::<u32>();

		// Check if `align_to` gave us the optimal result.
		//
		// If it didn't, use the slow path with more allocations
		if prefix.is_empty() && suffix.is_empty() {
			// We know that the newly-aligned slice will contain all the values
			ImageDataCow::Borrowed(bytes.align_to_mut::<u32>().1)
		} else {
			// XXX: Use `as_chunks` when it stabilizes.
			let u32pixels_buffer = bytes
				.chunks(4)
				.map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
				.collect();
			ImageDataCow::Owned(u32pixels_buffer)
		}
	}
}

/// A shim clipboard type that can have operations performed with it, but
/// does not represent an open clipboard itself.
///
/// Windows only allows one thread on the entire system to have the clipboard
/// open at once, so we have to open it very sparingly or risk causing the rest
/// of the system to be unresponsive. Instead, the clipboard is opened for
/// every operation and then closed afterwards.
pub(crate) struct Clipboard(());

// The other platforms have `Drop` implementation on their
// clipboard, so Windows should too for consistently.
impl Drop for Clipboard {
	fn drop(&mut self) {}
}

struct OpenClipboard<'clipboard> {
	_inner: clipboard_win::Clipboard,
	// The Windows clipboard can not be sent between threads once
	// open.
	_marker: PhantomData<*const ()>,
	_for_shim: &'clipboard mut Clipboard,
}

impl Clipboard {
	const DEFAULT_OPEN_ATTEMPTS: usize = 5;

	pub(crate) fn new() -> Result<Self, Error> {
		Ok(Self(()))
	}

	fn open(&mut self) -> Result<OpenClipboard, Error> {
		// Attempt to open the clipboard multiple times. On Windows, its common for something else to temporarily
		// be using it during attempts.
		//
		// For past work/evidence, see Firefox(https://searchfox.org/mozilla-central/source/widget/windows/nsClipboard.cpp#421) and
		// Chromium(https://source.chromium.org/chromium/chromium/src/+/main:ui/base/clipboard/clipboard_win.cc;l=86).
		//
		// Note: This does not use `Clipboard::new_attempts` because its implementation sleeps for `0ms`, which can
		// cause race conditions between closing/opening the clipboard in single-threaded apps.
		let mut attempts = Self::DEFAULT_OPEN_ATTEMPTS;
		let clipboard = loop {
			match clipboard_win::Clipboard::new() {
				Ok(this) => break Ok(this),
				Err(err) => match attempts {
					0 => break Err(err),
					_ => attempts -= 1,
				},
			}

			// The default value matches Chromium's implementation, but could be tweaked later.
			thread::sleep(Duration::from_millis(5));
		}
		.map_err(|_| Error::ClipboardOccupied)?;

		Ok(OpenClipboard { _inner: clipboard, _marker: PhantomData, _for_shim: self })
	}
}

// Note: In all of the builders, a clipboard opening result is stored.
// This is done for a few reasons:
// 1. consistently with the other platforms which can have an occupied clipboard.
// 	It is better if the operation fails at the most similar place on all platforms.
// 2. `{Get, Set, Clear}::new()` don't return a `Result`. Windows is the only case that
// 	needs this kind of handling, so it doesn't need to affect the other APIs.
// 3. Due to how the clipboard works on Windows, we need to open it for every operation
// and keep it open until its finished. This approach allows RAII to still be applicable.

pub(crate) struct Get<'clipboard> {
	clipboard: Result<OpenClipboard<'clipboard>, Error>,
}

impl<'clipboard> Get<'clipboard> {
	pub(crate) fn new(clipboard: &'clipboard mut Clipboard) -> Self {
		Self { clipboard: clipboard.open() }
	}

	pub(crate) fn text(self) -> Result<String, Error> {
		let _clipboard_assertion = self.clipboard?;
		Self::text_()
	}

	fn text_() -> Result<String, Error> {
		const FORMAT: u32 = clipboard_win::formats::CF_UNICODETEXT;

		// XXX: ToC/ToU race conditions are not possible because we are the sole owners of the clipboard currently.
		if !clipboard_win::is_format_avail(FORMAT) {
			return Err(Error::ContentNotAvailable);
		}

		let Some(text_size) = clipboard_win::raw::size(FORMAT) else {
			return Err(last_error("failed to read clipboard text size"));
		};

		// Allocate the specific number of WTF-16 characters we need to receive.
		// This division is always accurate because Windows uses 16-bit characters.
		let mut out: Vec<u16> = vec![0u16; text_size.get() / 2];

		let bytes_read = {
			// SAFETY: The source slice has a greater alignment than the resulting one.
			let out: &mut [u8] =
				unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr().cast(), out.len() * 2) };

			let mut bytes_read = clipboard_win::raw::get(FORMAT, out)
				.map_err(|e| map_error_code("failed to read clipboard string", e))?;

			// Convert the number of bytes read to the number of `u16`s
			bytes_read /= 2;

			// Remove the NUL terminator, if it existed.
			if let Some(last) = out.last().copied() {
				if last == 0 {
					bytes_read -= 1;
				}
			}

			bytes_read
		};

		// Create a UTF-8 string from WTF-16 data, if it was valid.
		String::from_utf16(&out[..bytes_read])
			.map_err(|e| into_unknown("failed to convert string from utf16", e))
	}

	pub(crate) fn rtf(self) -> Result<String, Error> {
		let _clipboard_assertion = self.clipboard?;
		Self::rtf_()
	}

	#[inline]
	fn rtf_() -> Result<String, Error> {
		let format = register_format_(CFSTR_MIME_RICHTEXT)?;

		// XXX: ToC/ToU race conditions are not possible because we are the sole owners of the clipboard currently.
		if !clipboard_win::is_format_avail(format) {
			return Err(Error::ContentNotAvailable);
		}

		let mut data = Vec::new();
		clipboard_win::raw::get_vec(format, &mut data)
			.map_err(|e| map_error_code("failed to read clipboard image data", e))?;
		Ok(String::from_utf8_lossy(&data).into_owned())
	}

	pub(crate) fn html(self) -> Result<String, Error> {
		let _clipboard_assertion = self.clipboard?;
		Self::html_()
	}

	fn html_() -> Result<String, Error> {
		match Html::new() {
			Some(h) => {
				let mut out = Vec::new();
				match h.read_clipboard(&mut out) {
					Ok(_s) => {}
					Err(e) => {
						return Err(map_error_code("failed to read clipboard html", e));
					}
				}
				String::from_utf8(out)
					.map_err(|e| into_unknown("failed to write html from utf8", e))
			}
			None => Err(Error::ContentNotAvailable),
		}
	}

	pub(crate) fn image(self) -> Result<ImageData<'static>, Error> {
		let _clipboard_assertion = self.clipboard?;
		Self::image_()
	}

	fn image_() -> Result<ImageData<'static>, Error> {
		match Self::image_svg() {
			Err(Error::ContentNotAvailable) => match Self::image_png(true) {
				Err(Error::ContentNotAvailable) => Self::image_dibv5(),
				result => result,
			},
			result => result,
		}
	}

	fn image_dibv5() -> Result<ImageData<'static>, Error> {
		const FORMAT: u32 = clipboard_win::formats::CF_DIBV5;

		if !clipboard_win::is_format_avail(FORMAT) {
			return Err(Error::ContentNotAvailable);
		}

		// If the clipboard holds only CF_BITMAP (e.g. after PrtSc), rendering CF_DIBV5 first makes
		// Windows build CF_DIB from that CF_DIBV5. Its repeated BI_BITFIELDS masks then become the
		// first three pixels of CF_DIB, so CF_DIB readers such as browsers paste a shifted image.
		// Render CF_DIB first; if that fails, the read below goes on as before.
		if Self::bitmap_is_original() {
			let _ = clipboard_win::raw::get_clipboard_data(clipboard_win::formats::CF_DIB);
		}

		let mut data = Vec::new();

		clipboard_win::raw::get_vec(FORMAT, &mut data)
			.map_err(|e| map_error_code("failed to read clipboard image data", e))?;

		image_data::read_cf_dibv5(&data)
	}

	/// Whether CF_BITMAP comes before CF_DIB and CF_DIBV5 in the clipboard's format list. Windows
	/// lists the format an app placed before the formats it converts it to, so this is true
	/// whenever the DIB formats are built from an app's bitmap. It is also true when an app lists
	/// CF_BITMAP before DIB formats it placed itself, and when the list cannot be read.
	fn bitmap_is_original() -> bool {
		use clipboard_win::formats::{CF_BITMAP, CF_DIB, CF_DIBV5};
		clipboard_win::EnumFormats::new()
			.find(|f| matches!(*f, CF_BITMAP | CF_DIB | CF_DIBV5))
			.map_or(true, |f| f == CF_BITMAP)
	}

	fn image_png(native: bool) -> Result<ImageData<'static>, Error> {
		let mut format = register_format_(CFSTR_MIME_PNG)?;
		if !clipboard_win::is_format_avail(format) {
			if !native {
				return Err(Error::ContentNotAvailable);
			}
			format = register_format_(CFSTR_WIN_PNG)?;
			if !clipboard_win::is_format_avail(format) {
				return Err(Error::ContentNotAvailable);
			}
		}

		let mut data = Vec::new();
		clipboard_win::raw::get_vec(format, &mut data)
			.map_err(|e| map_error_code("failed to read clipboard image data", e))?;
		Ok(ImageData::png(data.into()))
	}

	fn image_svg() -> Result<ImageData<'static>, Error> {
		let format = register_format_(CFSTR_MIME_SVG_XML)?;
		if !clipboard_win::is_format_avail(format) {
			return Err(Error::ContentNotAvailable);
		}

		let mut data = Vec::new();
		clipboard_win::raw::get_vec(format, &mut data)
			.map_err(|e| map_error_code("failed to read clipboard image data", e))?;
		Ok(ImageData::Svg(String::from_utf8_lossy(&data).into_owned()))
	}

	pub(crate) fn special(self, format_name: &str) -> Result<Vec<u8>, Error> {
		let _clipboard_assertion = self.clipboard?;
		Self::special_(format_name)
	}

	fn special_(format_name: &str) -> Result<Vec<u8>, Error> {
		let format = register_format_(format_name)?;
		if !clipboard_win::is_format_avail(format) {
			return Err(Error::ContentNotAvailable);
		}

		let mut data = Vec::new();
		clipboard_win::raw::get_vec(format, &mut data)
			.map_err(|e| map_error_code("failed to read clipboard data", e))?;
		Ok(data)
	}

	pub(crate) fn formats(self, formats: &[ClipboardFormat]) -> Result<Vec<ClipboardData>, Error> {
		let _clipboard_assertion = self.clipboard?;

		let mut results = Vec::new();
		let mut err = None;
		let mut err_count = 0;
		for format in formats.iter() {
			let mut cur_err = None;
			match format {
				ClipboardFormat::Text => match Self::text_() {
					Ok(text) => {
						results.push(ClipboardData::Text(text));
					}
					Err(Error::ContentNotAvailable) => {
						results.push(ClipboardData::None);
					}
					Err(e) => {
						log::debug!("Error reading text from clipboard: {}", e);
						cur_err = Some(e);
					}
				},
				ClipboardFormat::Rtf => match Self::rtf_() {
					Ok(rtf) => results.push(ClipboardData::Rtf(rtf)),
					Err(Error::ContentNotAvailable) => results.push(ClipboardData::None),
					Err(e) => {
						log::debug!("Error reading RTF from clipboard: {}", e);
						cur_err = Some(e);
					}
				},
				ClipboardFormat::Html => match Self::html_() {
					Ok(html) => results.push(ClipboardData::Html(html)),
					Err(Error::ContentNotAvailable) => results.push(ClipboardData::None),
					Err(e) => {
						log::debug!("Error reading HTML from clipboard, {:?}", e);
						cur_err = Some(e);
					}
				},
				ClipboardFormat::ImageRgba => match Self::image_dibv5() {
					Ok(image) => results.push(ClipboardData::Image(image)),
					Err(Error::ContentNotAvailable) => results.push(ClipboardData::None),
					Err(e) => {
						log::debug!("Error reading image from clipboard, {:?}", e);
						cur_err = Some(e);
					}
				},
				// An app can offer one image both as a bitmap and as a native "PNG". If an ImageRgba
				// requested earlier in this call read the bitmap, the native "PNG" is skipped, or a
				// peer would paste the image twice.
				ClipboardFormat::ImagePng => match Self::image_png(
					!results.iter().any(|d| matches!(d, ClipboardData::Image(ImageData::Rgba(_)))),
				) {
					Ok(image) => results.push(ClipboardData::Image(image)),
					Err(Error::ContentNotAvailable) => results.push(ClipboardData::None),
					Err(e) => {
						log::debug!("Error reading PNG from clipboard, {:?}", e);
						cur_err = Some(e);
					}
				},
				ClipboardFormat::ImageSvg => match Self::image_svg() {
					Ok(image) => results.push(ClipboardData::Image(image)),
					Err(Error::ContentNotAvailable) => results.push(ClipboardData::None),
					Err(e) => {
						log::debug!("Error reading SVG from clipboard, {:?}", e);
						cur_err = Some(e);
					}
				},
				ClipboardFormat::Special(format_name) => match Self::special_(format_name) {
					Ok(data) => {
						results.push(ClipboardData::Special((format_name.to_string(), data)))
					}
					Err(Error::ContentNotAvailable) => results.push(ClipboardData::None),
					Err(e) => {
						log::debug!("Error reading special format from clipboard, {:?}", e);
						cur_err = Some(e);
					}
				},
			}
			if let Some(e) = cur_err {
				match e {
					Error::ClipboardOccupied => {
						// If the clipboard is occupied, we need to stop trying to read from it.
						return Err(e);
					}
					_ => {
						results.push(ClipboardData::None);
						err = Some(e);
						err_count += 1
					}
				}
			}
		}

		if err_count == formats.len() {
			if let Some(e) = err {
				Err(e)
			} else {
				// unreachable!() because `err_count == formats.len()`
				Ok(results)
			}
		} else {
			Ok(results)
		}
	}
}

pub(crate) struct Set<'clipboard> {
	clipboard: Result<OpenClipboard<'clipboard>, Error>,
	exclude_from_monitoring: bool,
	exclude_from_cloud: bool,
	exclude_from_history: bool,
}

impl<'clipboard> Set<'clipboard> {
	pub(crate) fn new(clipboard: &'clipboard mut Clipboard) -> Self {
		Self {
			clipboard: clipboard.open(),
			exclude_from_monitoring: false,
			exclude_from_cloud: false,
			exclude_from_history: false,
		}
	}

	pub(crate) fn text(self, data: Cow<'_, str>) -> Result<(), Error> {
		let open_clipboard = self.clipboard?;
		Self::text_(data, true)?;
		add_clipboard_exclusions(
			open_clipboard,
			self.exclude_from_monitoring,
			self.exclude_from_cloud,
			self.exclude_from_history,
		)
	}

	fn text_(data: Cow<'_, str>, clear: bool) -> Result<(), Error> {
		if clear {
			clipboard_win::raw::set_string(&data)
		} else {
			clipboard_win::raw::set_string_with(&data, options::NoClear)
		}
		.map_err(|e| map_error_code("Could not place the specified text to the clipboard", e))
	}

	pub(crate) fn rtf(self, data: Cow<'_, str>) -> Result<(), Error> {
		let open_clipboard = self.clipboard?;
		if let Err(e) = clipboard_win::raw::empty() {
			return Err(map_error_code("Failed to empty the clipboard. Got error code: {:?}", e));
		};

		Self::rtf_(data)?;
		add_clipboard_exclusions(
			open_clipboard,
			self.exclude_from_monitoring,
			self.exclude_from_cloud,
			self.exclude_from_history,
		)
	}

	#[inline]
	fn rtf_(data: Cow<'_, str>) -> Result<(), Error> {
		let format = register_format_(CFSTR_MIME_RICHTEXT)?;
		clipboard_win::raw::set_without_clear(format, data.as_bytes())
			.map_err(|e| map_error_code("failed to set without clear", e))
	}

	pub(crate) fn html(self, html: Cow<'_, str>, alt: Option<Cow<'_, str>>) -> Result<(), Error> {
		let open_clipboard = self.clipboard?;
		Self::html_(html, alt, true)?;
		add_clipboard_exclusions(
			open_clipboard,
			self.exclude_from_monitoring,
			self.exclude_from_cloud,
			self.exclude_from_history,
		)
	}

	fn html_(html: Cow<'_, str>, alt: Option<Cow<'_, str>>, clear: bool) -> Result<(), Error> {
		if clear {
			if let Err(e) = clipboard_win::raw::empty() {
				return Err(map_error_code("Failed to empty the clipboard, {:?}", e));
			};
		}

		let alt = match alt {
			Some(s) => s.into(),
			None => String::new(),
		};
		clipboard_win::raw::set_string_with(&alt, options::NoClear).map_err(|e| {
			map_error_code("Could not place the specified text to the clipboard", e)
		})?;

		Self::html_without_alt_(html)
	}

	#[inline]
	fn html_without_alt_(html: Cow<'_, str>) -> Result<(), Error> {
		let format = register_format_("HTML Format")?;
		let html = wrap_html(&html);
		clipboard_win::raw::set_without_clear(format, html.as_bytes())
			.map_err(|e| map_error_code("failed to set without clear", e))
	}

	pub(crate) fn image(self, image: ImageData) -> Result<(), Error> {
		let _open_clipboard = self.clipboard?;
		if let Err(e) = clipboard_win::raw::empty() {
			return Err(map_error_code("Failed to empty the clipboard", e));
		};
		Self::image_(image)
	}

	fn image_(image: ImageData) -> Result<(), Error> {
		match image {
			ImageData::Rgba(image) => Self::image_rgba(image),
			ImageData::Png(png) => Self::image_png(&png),
			ImageData::Svg(svg) => Self::image_svg(svg),
		}
	}

	#[inline]
	fn image_png(png: &[u8]) -> Result<(), Error> {
		image_data::add_png_file(png)?;
		// Most Win32 apps only paste bitmap formats. The PNG is already set, so a decode failure
		// still leaves usable data on the clipboard.
		if let Err(e) = image_data::add_cf_dibv5_from_png(png) {
			log::warn!("Failed to add CF_DIBV5 for the PNG image: {}", e);
		}
		Ok(())
	}

	#[inline]
	fn image_rgba(image: ImageRgba) -> Result<(), Error> {
		// XXX: The ordering of these functions is important, as some programs will grab the
		// first format available. PNGs tend to have better compatibility on Windows, so it is set first.
		image_data::add_png_file_from_rgba(&image)?;
		image_data::add_cf_dibv5(image)
	}

	#[inline]
	fn image_svg(svg: String) -> Result<(), Error> {
		let format = register_format_(CFSTR_MIME_SVG_XML)?;
		clipboard_win::raw::set_without_clear(format, svg.as_bytes())
			.map_err(|e| map_error_code("Failed to set SVG data to clipboard", e))
	}

	pub(crate) fn special(self, format_name: &str, data: &[u8]) -> Result<(), Error> {
		let open_clipboard = self.clipboard?;
		if let Err(e) = clipboard_win::raw::empty() {
			return Err(map_error_code("Failed to empty the clipboard", e));
		};
		Self::special_(format_name, data)?;
		add_clipboard_exclusions(
			open_clipboard,
			self.exclude_from_monitoring,
			self.exclude_from_cloud,
			self.exclude_from_history,
		)
	}

	#[inline]
	fn special_(format_name: &str, data: &[u8]) -> Result<(), Error> {
		let format = register_format_(format_name)?;
		clipboard_win::raw::set_without_clear(format, data)
			.map_err(|e| map_error_code("failed to set clipboard data", e))
	}

	// No need to implement checking `ClipboardOccupied` as the `Get` does.
	// Because it's a common case that `Get`s are called consecutively in multiple threads or processes.
	pub(crate) fn formats(self, data: &[ClipboardData]) -> Result<(), Error> {
		let open_clipboard = self.clipboard?;

		if let Err(e) = clipboard_win::raw::empty() {
			return Err(map_error_code("Failed to empty the clipboard", e));
		};

		let has_rgba =
			data.iter().any(|item| matches!(item, ClipboardData::Image(ImageData::Rgba(_))));
		for item in data.iter() {
			match item {
				ClipboardData::Text(text) => {
					Self::text_(text.clone().into(), false)?;
				}
				ClipboardData::Rtf(rtf) => {
					Self::rtf_(rtf.clone().into())?;
				}
				ClipboardData::Html(html) => {
					Self::html_without_alt_(html.clone().into())?;
				}
				// The RGBA image of the same batch already provides CF_DIBV5 and the native "PNG".
				// A peer reads this PNG apart from the RGBA, so it can be another or a broken image;
				// it only replaces "image/png", as before.
				ClipboardData::Image(ImageData::Png(png)) if has_rgba => {
					image_data::add_png_file_format(CFSTR_MIME_PNG, png)?;
				}
				ClipboardData::Image(image) => {
					Self::image_(image.clone())?;
				}
				ClipboardData::Special((format_name, data)) => {
					let format_name = format_name.as_str();
					Self::special_(format_name, data)?;
				}
				_ => {}
			}
		}

		add_clipboard_exclusions(
			open_clipboard,
			self.exclude_from_monitoring,
			self.exclude_from_cloud,
			self.exclude_from_history,
		)
	}
}

fn add_clipboard_exclusions(
	_open_clipboard: OpenClipboard<'_>,
	exclude_from_monitoring: bool,
	exclude_from_cloud: bool,
	exclude_from_history: bool,
) -> Result<(), Error> {
	/// `set` should be called with the registered format and a DWORD value of 0.
	///
	/// See https://docs.microsoft.com/en-us/windows/win32/dataxchg/clipboard-formats#cloud-clipboard-and-clipboard-history-formats
	const CLIPBOARD_EXCLUSION_DATA: &[u8] = &0u32.to_ne_bytes();

	// Clipboard exclusions are applied retroactively (we still have the clipboard lock) to the item that is currently in the clipboard.
	// See the MS docs on `CLIPBOARD_EXCLUSION_DATA` for specifics. Once the item is added to the clipboard,
	// tell Windows to remove it from cloud syncing and history.

	if exclude_from_monitoring {
		if let Some(format) =
			clipboard_win::register_format("ExcludeClipboardContentFromMonitorProcessing")
		{
			// The documentation states "place any data on the clipboard in this format to prevent...", and using the zero bytes
			// like the others for consistency works.
			clipboard_win::raw::set_without_clear(format.get(), CLIPBOARD_EXCLUSION_DATA).map_err(
				|e| map_error_code("failed to exclude data from clipboard monitoring", e),
			)?;
		}
	}

	if exclude_from_cloud {
		if let Some(format) = clipboard_win::register_format("CanUploadToCloudClipboard") {
			// We believe that it would be a logic error if this call failed, since we've validated the format is supported,
			// we still have full ownership of the clipboard and aren't moving it to another thread, and this is a well-documented operation.
			// Due to these reasons, `Error::Unknown` is used because we never expect the error path to be taken.
			clipboard_win::raw::set_without_clear(format.get(), CLIPBOARD_EXCLUSION_DATA)
				.map_err(|e| map_error_code("failed to exclude data from cloud clipboard", e))?;
		}
	}

	if exclude_from_history {
		if let Some(format) = clipboard_win::register_format("CanIncludeInClipboardHistory") {
			// See above for reasoning about using `Error::Unknown`.
			clipboard_win::raw::set_without_clear(format.get(), CLIPBOARD_EXCLUSION_DATA)
				.map_err(|e| map_error_code("failed to exclude data from clipboard history", e))?;
		}
	}

	Ok(())
}

/// Windows-specific extensions to the [`Set`](crate::Set) builder.
pub trait SetExtWindows: private::Sealed {
	/// Exclude the data which will be set on the clipboard from being processed
	/// at all, either in the local clipboard history or getting uploaded to the cloud.
	///
	/// If this is set, it is not recommended to call [exclude_from_cloud](SetExtWindows::exclude_from_cloud) or [exclude_from_history](SetExtWindows::exclude_from_history).
	fn exclude_from_monitoring(self) -> Self;

	/// Excludes the data which will be set on the clipboard from being uploaded to
	/// the Windows 10/11 [cloud clipboard].
	///
	/// [cloud clipboard]: https://support.microsoft.com/en-us/windows/clipboard-in-windows-c436501e-985d-1c8d-97ea-fe46ddf338c6
	fn exclude_from_cloud(self) -> Self;

	/// Excludes the data which will be set on the clipboard from being added to
	/// the system's [clipboard history] list.
	///
	/// [clipboard history]: https://support.microsoft.com/en-us/windows/get-help-with-clipboard-30375039-ce71-9fe4-5b30-21b7aab6b13f
	fn exclude_from_history(self) -> Self;
}

impl SetExtWindows for crate::Set<'_> {
	fn exclude_from_monitoring(mut self) -> Self {
		self.platform.exclude_from_monitoring = true;
		self
	}

	fn exclude_from_cloud(mut self) -> Self {
		self.platform.exclude_from_cloud = true;
		self
	}

	fn exclude_from_history(mut self) -> Self {
		self.platform.exclude_from_history = true;
		self
	}
}

pub(crate) struct Clear<'clipboard> {
	clipboard: Result<OpenClipboard<'clipboard>, Error>,
}

impl<'clipboard> Clear<'clipboard> {
	pub(crate) fn new(clipboard: &'clipboard mut Clipboard) -> Self {
		Self { clipboard: clipboard.open() }
	}

	pub(crate) fn clear(self) -> Result<(), Error> {
		let _clipboard_assertion = self.clipboard?;
		clipboard_win::empty().map_err(|e| map_error_code("failed to clear clipboard", e))
	}
}

#[inline]
fn register_format_(name: &str) -> Result<u32, Error> {
	Ok(clipboard_win::register_format(name)
		.ok_or_else(|| Error::unknown(format!("failed to register clipboard format \"{}\"", name)))?
		.get())
}

fn wrap_html(ctn: &str) -> String {
	let h_version = "Version:0.9";
	let h_start_html = "\r\nStartHTML:";
	let h_end_html = "\r\nEndHTML:";
	let h_start_frag = "\r\nStartFragment:";
	let h_end_frag = "\r\nEndFragment:";
	let c_start_frag = "\r\n<html>\r\n<body>\r\n<!--StartFragment-->\r\n";
	let c_end_frag = "\r\n<!--EndFragment-->\r\n</body>\r\n</html>";
	let h_len = h_version.len()
		+ h_start_html.len()
		+ 10 + h_end_html.len()
		+ 10 + h_start_frag.len()
		+ 10 + h_end_frag.len()
		+ 10;
	let n_start_html = h_len + 2;
	let n_start_frag = h_len + c_start_frag.len();
	let n_end_frag = n_start_frag + ctn.len();
	let n_end_html = n_end_frag + c_end_frag.len();
	format!(
		"{}{}{:010}{}{:010}{}{:010}{}{:010}{}{}{}",
		h_version,
		h_start_html,
		n_start_html,
		h_end_html,
		n_end_html,
		h_start_frag,
		n_start_frag,
		h_end_frag,
		n_end_frag,
		c_start_frag,
		ctn,
		c_end_frag,
	)
}

#[cfg(test)]
mod tests {
	use super::image_data::{read_cf_dibv5, rgba_to_win, win_to_rgba};
	use crate::common::ImageData;
	use std::mem::size_of;
	use windows_sys::Win32::Graphics::Gdi::{BITMAPV5HEADER, BI_BITFIELDS, BI_RGB, LCS_GM_IMAGES};

	#[test]
	fn conversion_between_win_and_rgba() {
		const DATA: [u8; 16] =
			[100, 100, 255, 100, 0, 0, 0, 255, 255, 100, 100, 255, 100, 255, 100, 100];

		let mut data = DATA;
		let _converted = unsafe { win_to_rgba(&mut data) };

		let mut data = DATA;
		let _converted = unsafe { rgba_to_win(&mut data) };

		let mut data = DATA;
		let _converted = unsafe { win_to_rgba(&mut data) };
		let _converted = unsafe { rgba_to_win(&mut data) };
		assert_eq!(data, DATA);

		let mut data = DATA;
		let _converted = unsafe { rgba_to_win(&mut data) };
		let _converted = unsafe { win_to_rgba(&mut data) };
		assert_eq!(data, DATA);
	}

	fn dibv5_test_data(
		width: usize,
		height: usize,
		compression: i32,
		alpha_mask: u32,
		pixels: &[u8],
	) -> Vec<u8> {
		let header = BITMAPV5HEADER {
			bV5Size: size_of::<BITMAPV5HEADER>() as u32,
			bV5Width: width as i32,
			bV5Height: height as i32,
			bV5Planes: 1,
			bV5BitCount: 32,
			bV5Compression: compression,
			bV5SizeImage: pixels.len() as u32,
			bV5XPelsPerMeter: 0,
			bV5YPelsPerMeter: 0,
			bV5ClrUsed: 0,
			bV5ClrImportant: 0,
			bV5RedMask: if compression == BI_BITFIELDS { 0x00ff0000 } else { 0 },
			bV5GreenMask: if compression == BI_BITFIELDS { 0x0000ff00 } else { 0 },
			bV5BlueMask: if compression == BI_BITFIELDS { 0x000000ff } else { 0 },
			bV5AlphaMask: alpha_mask,
			bV5CSType: 0,
			// SAFETY: Windows ignores this field because `bV5CSType` is not set to `LCS_CALIBRATED_RGB`.
			bV5Endpoints: unsafe { std::mem::zeroed() },
			bV5GammaRed: 0,
			bV5GammaGreen: 0,
			bV5GammaBlue: 0,
			bV5Intent: LCS_GM_IMAGES as u32,
			bV5ProfileData: 0,
			bV5ProfileSize: 0,
			bV5Reserved: 0,
		};

		let header_bytes = unsafe {
			std::slice::from_raw_parts(
				(&header as *const BITMAPV5HEADER) as *const u8,
				size_of::<BITMAPV5HEADER>(),
			)
		};

		let mut data = Vec::with_capacity(header_bytes.len() + pixels.len());
		data.extend_from_slice(header_bytes);
		data.extend_from_slice(pixels);
		data
	}

	#[test]
	fn read_cf_dibv5_repairs_all_black_missing_alpha() {
		let data = dibv5_test_data(2, 1, BI_RGB, 0, &[0, 0, 0, 0, 0, 0, 0, 0]);
		let ImageData::Rgba(image) = read_cf_dibv5(&data).unwrap() else {
			panic!("expected RGBA image");
		};

		assert_eq!(image.width, 2);
		assert_eq!(image.height, 1);
		assert_eq!(image.bytes.as_ref(), &[0, 0, 0, 255, 0, 0, 0, 255]);
	}

	/// Regression test: Firefox copies images as 24-bit `BI_RGB` with an alpha mask in the header.
	/// Trusting that mask made the whole image transparent.
	#[test]
	fn read_cf_dibv5_ignores_the_alpha_mask_of_a_24_bit_bitmap() {
		let mut data = dibv5_test_data(2, 1, BI_RGB, 0xff000000, &[30, 20, 10, 60, 50, 40, 0, 0]);
		let mut header: BITMAPV5HEADER = unsafe { std::ptr::read_unaligned(data.as_ptr().cast()) };
		header.bV5BitCount = 24;
		unsafe { std::ptr::write_unaligned(data.as_mut_ptr().cast(), header) };

		let ImageData::Rgba(image) = read_cf_dibv5(&data).unwrap() else {
			panic!("expected RGBA image");
		};

		assert_eq!(image.width, 2);
		assert_eq!(image.height, 1);
		assert_eq!(image.bytes.as_ref(), &[10, 20, 30, 255, 40, 50, 60, 255]);
	}

	/// Rebuilds `dibv5_test_data` in the layout Windows actually produces when
	/// it synthesises `CF_DIBV5`: the three `BI_BITFIELDS` masks are repeated
	/// between the header and the pixel data.
	fn dibv5_test_data_with_appended_masks(
		width: usize,
		height: usize,
		alpha_mask: u32,
		pixels: &[u8],
	) -> Vec<u8> {
		let base = dibv5_test_data(width, height, BI_BITFIELDS, alpha_mask, pixels);
		let header_size = size_of::<BITMAPV5HEADER>();

		let mut data = Vec::with_capacity(base.len() + 3 * size_of::<u32>());
		data.extend_from_slice(&base[..header_size]);
		for mask in [0x00ff_0000u32, 0x0000_ff00, 0x0000_00ff] {
			data.extend_from_slice(&mask.to_le_bytes());
		}
		data.extend_from_slice(&base[header_size..]);
		data
	}

	/// Regression test: reading the Windows-synthesised layout at `bV5Size`
	/// consumed the mask block as pixels, shifting the image left by 3 pixels.
	#[test]
	fn read_cf_dibv5_skips_appended_bitfield_masks() {
		let data =
			dibv5_test_data_with_appended_masks(2, 1, 0xff000000, &[30, 20, 10, 0, 60, 50, 40, 0]);

		let ImageData::Rgba(image) = read_cf_dibv5(&data).unwrap() else {
			panic!("expected RGBA image");
		};

		assert_eq!(image.width, 2);
		assert_eq!(image.height, 1);
		assert_eq!(image.bytes.as_ref(), &[10, 20, 30, 0, 40, 50, 60, 0]);
	}

	/// Regression test: the pixels of an indexed bitmap follow its colour table, and reading them
	/// right after the header decoded the table as pixels.
	#[test]
	fn read_cf_dibv5_skips_the_color_table() {
		// A 2×1 8-bit bitmap with the row [1, 0] and `bV5ClrUsed` 0, so all 256 colours are in the
		// table. Colour 0 is red and colour 1 is blue.
		let mut data = dibv5_test_data(2, 1, BI_RGB, 0, &[1, 0, 0, 0]);
		let mut header: BITMAPV5HEADER = unsafe { std::ptr::read_unaligned(data.as_ptr().cast()) };
		header.bV5BitCount = 8;
		unsafe { std::ptr::write_unaligned(data.as_mut_ptr().cast(), header) };
		let mut table = vec![0; 256 * 4];
		table[..8].copy_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
		let header_size = size_of::<BITMAPV5HEADER>();
		data.splice(header_size..header_size, table);

		let ImageData::Rgba(image) = read_cf_dibv5(&data).unwrap() else {
			panic!("expected RGBA image");
		};

		assert_eq!(image.width, 2);
		assert_eq!(image.height, 1);
		assert_eq!(image.bytes.as_ref(), &[0, 0, 255, 255, 255, 0, 0, 255]);
	}

	/// A clipboard block can be larger than the image it holds; spare bytes
	/// after the pixels must not be mistaken for an appended mask block.
	#[test]
	fn read_cf_dibv5_ignores_trailing_bytes() {
		let mut data =
			dibv5_test_data(2, 1, BI_BITFIELDS, 0xff000000, &[30, 20, 10, 0, 60, 50, 40, 0]);
		data.extend_from_slice(&[0; 12]);

		let ImageData::Rgba(image) = read_cf_dibv5(&data).unwrap() else {
			panic!("expected RGBA image");
		};

		assert_eq!(image.bytes.as_ref(), &[10, 20, 30, 0, 40, 50, 60, 0]);
	}

	#[test]
	fn read_cf_dibv5_preserves_declared_transparency() {
		let data = dibv5_test_data(2, 1, BI_BITFIELDS, 0xff000000, &[0, 0, 255, 0, 0, 255, 0, 0]);
		let ImageData::Rgba(image) = read_cf_dibv5(&data).unwrap() else {
			panic!("expected RGBA image");
		};

		assert_eq!(image.width, 2);
		assert_eq!(image.height, 1);
		assert_eq!(image.bytes.as_ref(), &[255, 0, 0, 0, 0, 255, 0, 0]);
	}

	#[test]
	#[ignore = "uses the system clipboard; run with `cargo test --lib -- --ignored`"]
	fn reading_a_bitmap_image_keeps_cf_dib_intact() {
		use clipboard_win::{formats::CF_DIB, raw};
		use windows_sys::Win32::Graphics::Gdi::BITMAPINFOHEADER;

		const WIDTH: i32 = 4;
		const HEIGHT: i32 = 2;
		let pixels: Vec<u8> =
			(0..(WIDTH * HEIGHT) as u8).flat_map(|i| [i * 30, 0x80, 0xff - i * 30, 0]).collect();
		let header = BITMAPINFOHEADER {
			biSize: size_of::<BITMAPINFOHEADER>() as u32,
			biWidth: WIDTH,
			biHeight: HEIGHT,
			biPlanes: 1,
			biBitCount: 32,
			biCompression: BI_RGB as u32,
			biSizeImage: pixels.len() as u32,
			biXPelsPerMeter: 0,
			biYPelsPerMeter: 0,
			biClrUsed: 0,
			biClrImportant: 0,
		};
		let header_bytes = unsafe {
			std::slice::from_raw_parts(
				(&header as *const BITMAPINFOHEADER) as *const u8,
				size_of::<BITMAPINFOHEADER>(),
			)
		};
		// `set_bitmap` takes a BMP file: "BM", file size, 4 reserved bytes, pixel offset.
		let offset = 14 + header_bytes.len();
		let mut bmp = b"BM".to_vec();
		bmp.extend_from_slice(&((offset + pixels.len()) as u32).to_le_bytes());
		bmp.extend_from_slice(&[0; 4]);
		bmp.extend_from_slice(&(offset as u32).to_le_bytes());
		bmp.extend_from_slice(header_bytes);
		bmp.extend_from_slice(&pixels);

		// Only CF_BITMAP, as PrtSc leaves the clipboard.
		{
			let _clipboard = clipboard_win::Clipboard::new_attempts(10).unwrap();
			raw::empty().unwrap();
			raw::set_bitmap(&bmp).unwrap();
		}

		crate::Clipboard::new().unwrap().get_image().unwrap();

		let mut dib = Vec::new();
		{
			let _clipboard = clipboard_win::Clipboard::new_attempts(10).unwrap();
			raw::get_vec(CF_DIB, &mut dib).unwrap();
		}
		assert!(dib.len() >= size_of::<BITMAPINFOHEADER>());
		let dib_header: BITMAPINFOHEADER =
			unsafe { std::ptr::read_unaligned(dib.as_ptr() as *const BITMAPINFOHEADER) };
		assert_eq!(
			(dib_header.biWidth, dib_header.biHeight, dib_header.biBitCount),
			(WIDTH, HEIGHT, 32)
		);
		let masks = if dib_header.biCompression == BI_BITFIELDS as u32 { 12 } else { 0 };
		let start = dib_header.biSize as usize + masks;
		let rgb = |px: &[u8]| px.chunks(4).map(|p| [p[0], p[1], p[2]]).collect::<Vec<_>>();
		assert_eq!(rgb(&dib[start..start + pixels.len()]), rgb(&pixels));
	}

	#[test]
	fn png_uses_the_formats_windows_apps_read() {
		use image::ImageEncoder;

		let rgba = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255];
		let mut png = Vec::new();
		image::codecs::png::PngEncoder::new(&mut png)
			.write_image(&rgba, 2, 2, image::ExtendedColorType::Rgba8)
			.unwrap();
		let native_png = clipboard_win::register_format("PNG").unwrap().get();
		let mut clipboard = crate::Clipboard::new().unwrap();

		// A PNG-only image, as RustDesk's "copy screenshot" sets it, must reach apps that read the
		// native "PNG" name or only paste bitmaps.
		clipboard
			.set_formats(&[crate::ClipboardData::Image(ImageData::png(png.clone().into()))])
			.unwrap();
		assert!(clipboard_win::is_format_avail(native_png));
		assert!(clipboard_win::is_format_avail(clipboard_win::formats::CF_DIB));
		let got = clipboard.get_formats(&[crate::ClipboardFormat::ImageRgba]).unwrap();
		let [crate::ClipboardData::Image(ImageData::Rgba(image))] = got.as_slice() else {
			panic!("expected an RGBA image, got {got:?}");
		};
		assert_eq!((image.width, image.height), (2, 2));
		assert_eq!(image.bytes.as_ref(), rgba.as_slice());

		// With an RGBA, the native "PNG" is encoded from it, even if the PNG beside it differs.
		let mut other = Vec::new();
		image::codecs::png::PngEncoder::new(&mut other)
			.write_image(&[0, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
			.unwrap();
		clipboard
			.set_formats(&[
				crate::ClipboardData::Image(ImageData::rgba(2, 2, rgba.clone().into())),
				crate::ClipboardData::Image(ImageData::png(other.into())),
			])
			.unwrap();
		let mut native = Vec::new();
		{
			let _open = clipboard_win::Clipboard::new_attempts(10).unwrap();
			clipboard_win::raw::get_vec(native_png, &mut native).unwrap();
		}
		assert_eq!(native, png);

		// A PNG that another app put only under the native name is read.
		{
			let _open = clipboard_win::Clipboard::new_attempts(10).unwrap();
			clipboard_win::raw::empty().unwrap();
			clipboard_win::raw::set_without_clear(native_png, &png).unwrap();
		}
		let got = clipboard.get_formats(&[crate::ClipboardFormat::ImagePng]).unwrap();
		assert!(
			matches!(
				got.as_slice(),
				[crate::ClipboardData::Image(ImageData::Png(bytes))] if bytes.as_ref() == png.as_slice()
			),
			"expected the native PNG, got {got:?}"
		);

		// Next to a bitmap, the native PNG is the same image, so only the RGBA is read.
		let mut dib = Vec::new();
		for v in [40u32, 2, 2] {
			dib.extend_from_slice(&v.to_le_bytes());
		}
		dib.extend_from_slice(&[1, 0, 32, 0]); // planes, bit count
		dib.extend_from_slice(&[0; 24]); // BI_RGB, no size, resolution or palette
		dib.extend_from_slice(&[255, 0, 0, 255, 255, 255, 255, 255]); // the PNG's bottom row, BGRA
		dib.extend_from_slice(&[0, 0, 255, 255, 0, 255, 0, 255]); // its top row
		{
			let _open = clipboard_win::Clipboard::new_attempts(10).unwrap();
			clipboard_win::raw::empty().unwrap();
			clipboard_win::raw::set_without_clear(native_png, &png).unwrap();
			clipboard_win::raw::set_without_clear(clipboard_win::formats::CF_DIB, &dib).unwrap();
		}
		let got = clipboard
			.get_formats(&[crate::ClipboardFormat::ImageRgba, crate::ClipboardFormat::ImagePng])
			.unwrap();
		assert!(
			matches!(
				got.as_slice(),
				[crate::ClipboardData::Image(ImageData::Rgba(_)), crate::ClipboardData::None]
			),
			"expected only the RGBA, got {got:?}"
		);
	}

	#[test]
	fn read_cf_dibv5_rejects_fewer_pixels_than_the_header_declares() {
		let mut data = dibv5_test_data(2, 2, BI_BITFIELDS, 0xff000000, &[0x80; 16]);
		// Drop the last row; the header still says 2x2.
		data.truncate(data.len() - 8);

		assert!(read_cf_dibv5(&data).is_err());
	}
}
