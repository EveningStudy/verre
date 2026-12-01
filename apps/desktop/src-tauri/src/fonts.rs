pub(crate) fn family_names() -> Result<Vec<String>, String> {
    let mut names = platform_family_names()?;
    names.retain(|name| !name.is_empty() && !name.starts_with('.'));
    names.sort_unstable();
    names.dedup();
    Ok(names)
}

#[cfg(target_os = "macos")]
fn platform_family_names() -> Result<Vec<String>, String> {
    use objc2_core_foundation::{CFArray, CFRetained, CFString};
    use objc2_core_text::CTFontManagerCopyAvailableFontFamilyNames;

    // SAFETY: CoreText documents the returned array as containing only CFStrings.
    let families = unsafe {
        CFRetained::cast_unchecked::<CFArray<CFString>>(CTFontManagerCopyAvailableFontFamilyNames())
    };
    Ok(families.iter().map(|name| name.to_string()).collect())
}

#[cfg(target_os = "windows")]
fn platform_family_names() -> Result<Vec<String>, String> {
    use windows::Win32::Graphics::DirectWrite::{
        DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, DWRITE_FACTORY_TYPE_SHARED,
    };

    unsafe {
        let factory: IDWriteFactory =
            DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).map_err(|error| error.to_string())?;
        let mut collection: Option<IDWriteFontCollection> = None;
        factory
            .GetSystemFontCollection(&mut collection, false)
            .map_err(|error| error.to_string())?;
        let collection = collection.ok_or("DirectWrite returned no system font collection")?;
        Ok((0..collection.GetFontFamilyCount())
            .filter_map(|index| {
                let names = collection
                    .GetFontFamily(index)
                    .ok()?
                    .GetFamilyNames()
                    .ok()?;
                localized_name(&names)
            })
            .collect())
    }
}

#[cfg(target_os = "windows")]
unsafe fn localized_name(
    names: &windows::Win32::Graphics::DirectWrite::IDWriteLocalizedStrings,
) -> Option<String> {
    use windows::core::{w, BOOL};

    unsafe {
        if names.GetCount() == 0 {
            return None;
        }
        let mut index = 0;
        let mut exists = BOOL(0);
        if names
            .FindLocaleName(w!("en-us"), &mut index, &mut exists)
            .is_err()
            || !exists.as_bool()
        {
            index = 0;
        }
        let len = names.GetStringLength(index).ok()? as usize;
        let mut buffer = vec![0u16; len + 1];
        names.GetString(index, &mut buffer).ok()?;
        Some(String::from_utf16_lossy(&buffer[..len]))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn platform_family_names() -> Result<Vec<String>, String> {
    let output = std::process::Command::new("fc-list")
        .args(["--format", "%{family[0]}\\n"])
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("fc-list exited with {}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect())
}
