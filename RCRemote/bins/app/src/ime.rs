//! Local IME composition for the remote canvas.

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::Input::Ime::*;

pub unsafe fn position(hwnd: HWND, point: POINT) {
    let context = ImmGetContext(hwnd);
    if context.is_invalid() {
        return;
    }
    let composition = COMPOSITIONFORM {
        dwStyle: CFS_POINT,
        ptCurrentPos: point,
        ..Default::default()
    };
    let _ = ImmSetCompositionWindow(context, &composition);
    let candidate = CANDIDATEFORM {
        dwStyle: CFS_CANDIDATEPOS,
        ptCurrentPos: point,
        ..Default::default()
    };
    let _ = ImmSetCandidateWindow(context, &candidate);
    let _ = ImmReleaseContext(hwnd, context);
}

pub unsafe fn result(hwnd: HWND) -> Option<Vec<u16>> {
    let context = ImmGetContext(hwnd);
    if context.is_invalid() {
        return None;
    }
    let size = ImmGetCompositionStringW(context, GCS_RESULTSTR, None, 0);
    let text = if size > 0 && size % 2 == 0 {
        let mut units = vec![0u16; size as usize / 2];
        let copied = ImmGetCompositionStringW(
            context,
            GCS_RESULTSTR,
            Some(units.as_mut_ptr().cast()),
            size as u32,
        );
        (copied == size).then_some(units)
    } else {
        None
    };
    let _ = ImmReleaseContext(hwnd, context);
    text
}

pub unsafe fn cancel(hwnd: HWND) {
    let context = ImmGetContext(hwnd);
    if !context.is_invalid() {
        let _ = ImmNotifyIME(context, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
        let _ = ImmReleaseContext(hwnd, context);
    }
}
