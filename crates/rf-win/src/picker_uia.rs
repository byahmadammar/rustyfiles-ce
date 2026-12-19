#![allow(non_upper_case_globals)]
//! Windows UI Automation (UIA) provider for RustyFiles's Open / Save / Folder picker window.
//!
//! GPUI draws its controls on a single DirectComposition surface without Win32 child `HWND`s, so UIA-based screen readers and
//! automation tools cannot otherwise inspect or drive the file name box or the Save / Open / Cancel buttons. Subclassing the picker
//! `HWND` on `WM_GETOBJECT` exposes a minimal 4-node UIA tree (`Window` -> `Edit` `"1001"`, accept `Button` `"1"`, cancel `Button`
//! `"2"`) that matches standard Windows file dialog automation IDs and patterns (`ValuePattern`, `InvokePattern`), and pushes UIA
//! commands directly through a caller-supplied callback so the UI side wakes only when a command arrives (no idle polling).

use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayPutElement};
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::Accessibility::{
    IInvokeProvider, IInvokeProvider_Impl, IRawElementProviderFragment,
    IRawElementProviderFragment_Impl, IRawElementProviderFragmentRoot,
    IRawElementProviderFragmentRoot_Impl, IRawElementProviderSimple,
    IRawElementProviderSimple_Impl, IValueProvider, IValueProvider_Impl, NavigateDirection,
    NavigateDirection_FirstChild, NavigateDirection_LastChild, NavigateDirection_NextSibling,
    NavigateDirection_Parent, NavigateDirection_PreviousSibling, ProviderOptions,
    ProviderOptions_ServerSideProvider, ProviderOptions_UseComThreading,
    UIA_AutomationIdPropertyId, UIA_ButtonControlTypeId, UIA_ClassNamePropertyId,
    UIA_ControlTypePropertyId, UIA_EditControlTypeId, UIA_InvokePatternId, UIA_IsEnabledPropertyId,
    UIA_IsInvokePatternAvailablePropertyId, UIA_IsKeyboardFocusablePropertyId,
    UIA_IsValuePatternAvailablePropertyId, UIA_NamePropertyId, UIA_PATTERN_ID, UIA_PROPERTY_ID,
    UIA_ValuePatternId, UIA_WindowControlTypeId, UiaAppendRuntimeId, UiaDisconnectProvider,
    UiaHostProviderFromHwnd, UiaRect, UiaReturnRawElementProvider, UiaRootObjectId,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, WM_GETOBJECT, WM_NCDESTROY};
use windows::core::{BSTR, IUnknown, IUnknownImpl, Interface, PCWSTR, Result, implement};

const SUBCLASS_ID: usize = 0x5246_5549; // "RFUI"

/// Commands sent from UIA clients back to the GPUI picker window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerUiaCmd {
    SetName(String),
    Accept,
    Cancel,
}

/// Static labels and initial state used to expose the picker over UIA.
#[derive(Debug, Clone)]
pub struct PickerUiaConfig {
    pub title: String,
    pub edit_label: String,
    pub ok_label: String,
    /// The Cancel button's name in the interface's language (it was always "Cancel").
    pub cancel_label: String,
    pub initial_name: String,
}

/// The parts of the picker a UIA client sees, for [`PickerUiaHandle::set_bounds`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerPart {
    Name,
    Accept,
    Cancel,
}

struct SharedState {
    hwnd: isize,
    title: String,
    edit_label: String,
    ok_label: String,
    cancel_label: String,
    name: Mutex<String>,
    /// Where each part was last drawn, in the window's client pixels (left, top, width, height), in `ChildKind::index` order: what a
    /// screen reader outlines. `None` until the first frame; then the estimate below is used.
    drawn: Mutex<[Option<(i32, i32, i32, i32)>; 3]>,
    /// Cleared deterministically when `PickerUiaHandle` drops (or on `WM_NCDESTROY`) so any lingering COM reference held by
    /// UIAutomationCore cannot keep the UI command channel open after the picker closes.
    on_cmd: Mutex<Option<Box<dyn Fn(PickerUiaCmd) + Send + Sync>>>,
}

impl SharedState {
    fn emit(&self, cmd: PickerUiaCmd) {
        if let Some(cb) = self
            .on_cmd
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            cb(cmd);
        }
    }

    fn clear_callback(&self) {
        *self.on_cmd.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn window_rect(&self) -> UiaRect {
        let mut r = RECT::default();
        if self.hwnd != 0
            && unsafe { GetWindowRect(HWND(self.hwnd as *mut c_void), &mut r) }.is_ok()
        {
            UiaRect {
                left: r.left as f64,
                top: r.top as f64,
                width: (r.right - r.left).max(1) as f64,
                height: (r.bottom - r.top).max(1) as f64,
            }
        } else {
            UiaRect {
                left: 0.0,
                top: 0.0,
                width: 800.0,
                height: 600.0,
            }
        }
    }

    fn child_rect(&self, kind: ChildKind) -> UiaRect {
        let drawn = self.drawn.lock().unwrap_or_else(|p| p.into_inner())[kind.index()];
        if let Some((l, t, w, h)) = drawn
            && self.hwnd != 0
        {
            let mut pt = POINT { x: l, y: t };
            if unsafe { ClientToScreen(HWND(self.hwnd as *mut c_void), &mut pt) }.as_bool() {
                return UiaRect {
                    left: pt.x as f64,
                    top: pt.y as f64,
                    width: w.max(1) as f64,
                    height: h.max(1) as f64,
                };
            }
        }
        let w = self.window_rect();
        let strip_h = 44.0_f64.min(w.height * 0.25).max(1.0);
        let top = w.top + (w.height - strip_h - 8.0).max(0.0);
        let btn_w = 96.0_f64.min(w.width * 0.2).max(24.0);
        match kind {
            ChildKind::Edit => UiaRect {
                left: w.left + 12.0,
                top,
                width: (w.width - btn_w * 2.0 - 48.0).max(40.0),
                height: strip_h,
            },
            ChildKind::Accept => UiaRect {
                left: w.left + (w.width - btn_w * 2.0 - 24.0).max(0.0),
                top,
                width: btn_w,
                height: strip_h,
            },
            ChildKind::Cancel => UiaRect {
                left: w.left + (w.width - btn_w - 12.0).max(0.0),
                top,
                width: btn_w,
                height: strip_h,
            },
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChildKind {
    Edit = 1,
    Accept = 2,
    Cancel = 3,
}

impl ChildKind {
    fn from_index(i: usize) -> Option<Self> {
        match i {
            0 => Some(Self::Edit),
            1 => Some(Self::Accept),
            2 => Some(Self::Cancel),
            _ => None,
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Edit => 0,
            Self::Accept => 1,
            Self::Cancel => 2,
        }
    }
}

fn runtime_id_array(child_id: i32) -> Result<*mut windows::Win32::System::Com::SAFEARRAY> {
    unsafe {
        let psa = SafeArrayCreateVector(VT_I4, 0, 2);
        if psa.is_null() {
            return Err(windows::Win32::Foundation::E_OUTOFMEMORY.into());
        }
        let vals = [UiaAppendRuntimeId as i32, child_id];
        for (i, v) in vals.iter().enumerate() {
            let idx = i as i32;
            SafeArrayPutElement(psa, &idx, (v as *const i32).cast())?;
        }
        Ok(psa)
    }
}

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IRawElementProviderFragmentRoot
)]
struct RootProvider {
    state: Arc<SharedState>,
}

impl RootProvider {
    fn child(&self, kind: ChildKind) -> IRawElementProviderFragment {
        match kind {
            ChildKind::Edit => EditProvider {
                state: self.state.clone(),
            }
            .into(),
            ChildKind::Accept => ButtonProvider {
                state: self.state.clone(),
                kind: ChildKind::Accept,
            }
            .into(),
            ChildKind::Cancel => ButtonProvider {
                state: self.state.clone(),
                kind: ChildKind::Cancel,
            }
            .into(),
        }
    }
}

impl IRawElementProviderSimple_Impl for RootProvider_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider | ProviderOptions_UseComThreading)
    }

    fn GetPatternProvider(&self, _patternid: UIA_PATTERN_ID) -> Result<IUnknown> {
        Err(windows::core::Error::empty())
    }

    fn GetPropertyValue(&self, propertyid: UIA_PROPERTY_ID) -> Result<VARIANT> {
        match propertyid {
            UIA_ControlTypePropertyId => Ok(VARIANT::from(UIA_WindowControlTypeId.0)),
            UIA_NamePropertyId => Ok(VARIANT::from(BSTR::from(self.state.title.as_str()))),
            UIA_IsEnabledPropertyId => Ok(VARIANT::from(true)),
            _ => Ok(VARIANT::default()),
        }
    }

    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        if self.state.hwnd == 0 {
            return Err(windows::core::Error::empty());
        }
        unsafe { UiaHostProviderFromHwnd(HWND(self.state.hwnd as *mut c_void)) }
    }
}

impl IRawElementProviderFragment_Impl for RootProvider_Impl {
    fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
        match direction {
            NavigateDirection_FirstChild => Ok(self.child(ChildKind::Edit)),
            NavigateDirection_LastChild => Ok(self.child(ChildKind::Cancel)),
            _ => Err(windows::core::Error::empty()),
        }
    }

    fn GetRuntimeId(&self) -> Result<*mut windows::Win32::System::Com::SAFEARRAY> {
        runtime_id_array(0)
    }

    fn BoundingRectangle(&self) -> Result<UiaRect> {
        Ok(self.state.window_rect())
    }

    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut windows::Win32::System::Com::SAFEARRAY> {
        Ok(std::ptr::null_mut())
    }

    fn SetFocus(&self) -> Result<()> {
        Ok(())
    }

    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        self.as_interface::<IRawElementProviderSimple>().cast()
    }
}

impl IRawElementProviderFragmentRoot_Impl for RootProvider_Impl {
    fn ElementProviderFromPoint(&self, x: f64, y: f64) -> Result<IRawElementProviderFragment> {
        for kind in [ChildKind::Edit, ChildKind::Accept, ChildKind::Cancel] {
            let r = self.state.child_rect(kind);
            if x >= r.left && x <= r.left + r.width && y >= r.top && y <= r.top + r.height {
                return Ok(self.child(kind));
            }
        }
        self.as_interface::<IRawElementProviderSimple>().cast()
    }

    fn GetFocus(&self) -> Result<IRawElementProviderFragment> {
        Ok(self.child(ChildKind::Edit))
    }
}

#[implement(IRawElementProviderSimple, IRawElementProviderFragment, IValueProvider)]
struct EditProvider {
    state: Arc<SharedState>,
}

impl IRawElementProviderSimple_Impl for EditProvider_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider | ProviderOptions_UseComThreading)
    }

    fn GetPatternProvider(&self, patternid: UIA_PATTERN_ID) -> Result<IUnknown> {
        if patternid == UIA_ValuePatternId {
            self.as_interface::<IValueProvider>().cast()
        } else {
            Err(windows::core::Error::empty())
        }
    }

    fn GetPropertyValue(&self, propertyid: UIA_PROPERTY_ID) -> Result<VARIANT> {
        match propertyid {
            UIA_ControlTypePropertyId => Ok(VARIANT::from(UIA_EditControlTypeId.0)),
            UIA_NamePropertyId => Ok(VARIANT::from(BSTR::from(self.state.edit_label.as_str()))),
            UIA_AutomationIdPropertyId => Ok(VARIANT::from(BSTR::from("1001"))),
            UIA_ClassNamePropertyId => Ok(VARIANT::from(BSTR::from("Edit"))),
            UIA_IsEnabledPropertyId
            | UIA_IsKeyboardFocusablePropertyId
            | UIA_IsValuePatternAvailablePropertyId => Ok(VARIANT::from(true)),
            _ => Ok(VARIANT::default()),
        }
    }

    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        Err(windows::core::Error::empty())
    }
}

impl IRawElementProviderFragment_Impl for EditProvider_Impl {
    fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
        navigate_child(&self.state, ChildKind::Edit, direction)
    }

    fn GetRuntimeId(&self) -> Result<*mut windows::Win32::System::Com::SAFEARRAY> {
        runtime_id_array(ChildKind::Edit as i32)
    }

    fn BoundingRectangle(&self) -> Result<UiaRect> {
        Ok(self.state.child_rect(ChildKind::Edit))
    }

    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut windows::Win32::System::Com::SAFEARRAY> {
        Ok(std::ptr::null_mut())
    }

    fn SetFocus(&self) -> Result<()> {
        Ok(())
    }

    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        let root: IRawElementProviderFragmentRoot = RootProvider {
            state: self.state.clone(),
        }
        .into();
        Ok(root)
    }
}

impl IValueProvider_Impl for EditProvider_Impl {
    fn SetValue(&self, val: &PCWSTR) -> Result<()> {
        let text = unsafe { val.to_string() }.unwrap_or_default();
        *self.state.name.lock().unwrap_or_else(|p| p.into_inner()) = text.clone();
        self.state.emit(PickerUiaCmd::SetName(text));
        Ok(())
    }

    fn Value(&self) -> Result<BSTR> {
        let text = self
            .state
            .name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        Ok(BSTR::from(text))
    }

    fn IsReadOnly(&self) -> Result<windows::core::BOOL> {
        Ok(false.into())
    }
}

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IInvokeProvider
)]
struct ButtonProvider {
    state: Arc<SharedState>,
    kind: ChildKind,
}

impl IRawElementProviderSimple_Impl for ButtonProvider_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider | ProviderOptions_UseComThreading)
    }

    fn GetPatternProvider(&self, patternid: UIA_PATTERN_ID) -> Result<IUnknown> {
        if patternid == UIA_InvokePatternId {
            self.as_interface::<IInvokeProvider>().cast()
        } else {
            Err(windows::core::Error::empty())
        }
    }

    fn GetPropertyValue(&self, propertyid: UIA_PROPERTY_ID) -> Result<VARIANT> {
        let (auto_id, name) = match self.kind {
            ChildKind::Accept => ("1", self.state.ok_label.as_str()),
            ChildKind::Cancel => ("2", self.state.cancel_label.as_str()),
            ChildKind::Edit => unreachable!(),
        };
        match propertyid {
            UIA_ControlTypePropertyId => Ok(VARIANT::from(UIA_ButtonControlTypeId.0)),
            UIA_NamePropertyId => Ok(VARIANT::from(BSTR::from(name))),
            UIA_AutomationIdPropertyId => Ok(VARIANT::from(BSTR::from(auto_id))),
            UIA_ClassNamePropertyId => Ok(VARIANT::from(BSTR::from("Button"))),
            UIA_IsEnabledPropertyId
            | UIA_IsKeyboardFocusablePropertyId
            | UIA_IsInvokePatternAvailablePropertyId => Ok(VARIANT::from(true)),
            _ => Ok(VARIANT::default()),
        }
    }

    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        Err(windows::core::Error::empty())
    }
}

impl IRawElementProviderFragment_Impl for ButtonProvider_Impl {
    fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
        navigate_child(&self.state, self.kind, direction)
    }

    fn GetRuntimeId(&self) -> Result<*mut windows::Win32::System::Com::SAFEARRAY> {
        runtime_id_array(self.kind as i32)
    }

    fn BoundingRectangle(&self) -> Result<UiaRect> {
        Ok(self.state.child_rect(self.kind))
    }

    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut windows::Win32::System::Com::SAFEARRAY> {
        Ok(std::ptr::null_mut())
    }

    fn SetFocus(&self) -> Result<()> {
        Ok(())
    }

    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        let root: IRawElementProviderFragmentRoot = RootProvider {
            state: self.state.clone(),
        }
        .into();
        Ok(root)
    }
}

impl IInvokeProvider_Impl for ButtonProvider_Impl {
    fn Invoke(&self) -> Result<()> {
        let cmd = match self.kind {
            ChildKind::Accept => PickerUiaCmd::Accept,
            ChildKind::Cancel => PickerUiaCmd::Cancel,
            ChildKind::Edit => return Ok(()),
        };
        self.state.emit(cmd);
        Ok(())
    }
}

fn navigate_child(
    state: &Arc<SharedState>,
    kind: ChildKind,
    direction: NavigateDirection,
) -> Result<IRawElementProviderFragment> {
    let idx = kind.index();
    match direction {
        NavigateDirection_Parent => {
            let root: IRawElementProviderFragment = RootProvider {
                state: state.clone(),
            }
            .into();
            Ok(root)
        }
        NavigateDirection_PreviousSibling => {
            let prev = idx
                .checked_sub(1)
                .and_then(ChildKind::from_index)
                .ok_or_else(windows::core::Error::empty)?;
            Ok(make_child(state, prev))
        }
        NavigateDirection_NextSibling => {
            let next = ChildKind::from_index(idx + 1).ok_or_else(windows::core::Error::empty)?;
            Ok(make_child(state, next))
        }
        _ => Err(windows::core::Error::empty()),
    }
}

fn make_child(state: &Arc<SharedState>, kind: ChildKind) -> IRawElementProviderFragment {
    match kind {
        ChildKind::Edit => EditProvider {
            state: state.clone(),
        }
        .into(),
        ChildKind::Accept => ButtonProvider {
            state: state.clone(),
            kind: ChildKind::Accept,
        }
        .into(),
        ChildKind::Cancel => ButtonProvider {
            state: state.clone(),
            kind: ChildKind::Cancel,
        }
        .into(),
    }
}

struct SubclassData {
    root: IRawElementProviderSimple,
    state: Arc<SharedState>,
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    refdata: usize,
) -> LRESULT {
    if msg == WM_GETOBJECT && (lparam.0 as i32) == UiaRootObjectId && refdata != 0 {
        let data = unsafe { &*(refdata as *const SubclassData) };
        return unsafe { UiaReturnRawElementProvider(hwnd, wparam, lparam, &data.root) };
    }
    if msg == WM_NCDESTROY && refdata != 0 {
        if unsafe { RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID) }.as_bool() {
            let data = unsafe { Box::from_raw(refdata as *mut SubclassData) };
            data.state.clear_callback();
            let _ = unsafe { UiaDisconnectProvider(&data.root) };
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Handle kept by the picker session to sync the name box and keep the UIA subclass alive until the picker closes.
pub struct PickerUiaHandle {
    hwnd: isize,
    state: Arc<SharedState>,
    root: IRawElementProviderSimple,
    subclass_ptr: usize,
}

impl PickerUiaHandle {
    pub fn set_name(&self, name: &str) {
        *self.state.name.lock().unwrap_or_else(|p| p.into_inner()) = name.to_string();
    }

    /// Where `part` was drawn, in the window's client pixels: UIA clients get its real place on the screen.
    pub fn set_bounds(&self, part: PickerPart, rect: (i32, i32, i32, i32)) {
        let i = match part {
            PickerPart::Name => ChildKind::Edit.index(),
            PickerPart::Accept => ChildKind::Accept.index(),
            PickerPart::Cancel => ChildKind::Cancel.index(),
        };
        self.state.drawn.lock().unwrap_or_else(|p| p.into_inner())[i] = Some(rect);
    }
}

impl Drop for PickerUiaHandle {
    fn drop(&mut self) {
        self.state.clear_callback();
        if self.hwnd != 0 {
            if unsafe {
                RemoveWindowSubclass(
                    HWND(self.hwnd as *mut c_void),
                    Some(subclass_proc),
                    SUBCLASS_ID,
                )
            }
            .as_bool()
                && self.subclass_ptr != 0
            {
                let data = unsafe { Box::from_raw(self.subclass_ptr as *mut SubclassData) };
                let _ = unsafe { UiaDisconnectProvider(&data.root) };
            } else {
                let _ = unsafe { UiaDisconnectProvider(&self.root) };
            }
        }
    }
}

/// Attaches the UIA provider to `hwnd` via `SetWindowSubclass`. `on_cmd` is called directly from the provider when a UIA client sets
/// the file name or invokes Accept / Cancel, so the caller can push into an async channel without polling.
pub fn attach(
    hwnd: isize,
    cfg: PickerUiaConfig,
    on_cmd: impl Fn(PickerUiaCmd) + Send + Sync + 'static,
) -> Option<PickerUiaHandle> {
    if hwnd == 0 {
        return None;
    }
    let state = Arc::new(SharedState {
        hwnd,
        title: cfg.title,
        edit_label: cfg.edit_label,
        ok_label: cfg.ok_label,
        cancel_label: cfg.cancel_label,
        name: Mutex::new(cfg.initial_name),
        drawn: Mutex::new([None; 3]),
        on_cmd: Mutex::new(Some(Box::new(on_cmd))),
    });
    let root: IRawElementProviderSimple = RootProvider {
        state: state.clone(),
    }
    .into();
    let data = Box::new(SubclassData {
        root: root.clone(),
        state: state.clone(),
    });
    let ptr = Box::into_raw(data) as usize;
    let ok = unsafe {
        SetWindowSubclass(
            HWND(hwnd as *mut c_void),
            Some(subclass_proc),
            SUBCLASS_ID,
            ptr,
        )
    }
    .as_bool();
    if !ok {
        unsafe { drop(Box::from_raw(ptr as *mut SubclassData)) };
        return None;
    }
    Some(PickerUiaHandle {
        hwnd,
        state,
        root,
        subclass_ptr: ptr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SendMessageW, WNDCLASSW,
        WS_OVERLAPPEDWINDOW,
    };

    #[test]
    fn uia_tree_exposes_standard_ids_and_drives_value_and_invoke() {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(SharedState {
            hwnd: 0,
            title: "Save As".into(),
            edit_label: "File name:".into(),
            ok_label: "Save".into(),
            cancel_label: "Cancel".into(),
            name: Mutex::new("initial.txt".into()),
            drawn: Mutex::new([None; 3]),
            on_cmd: Mutex::new(Some(Box::new(move |cmd| {
                let _ = tx.send(cmd);
            }))),
        });
        let root: IRawElementProviderFragment = RootProvider {
            state: state.clone(),
        }
        .into();
        let edit = unsafe { root.Navigate(NavigateDirection_FirstChild) }.expect("edit");
        let accept = unsafe { edit.Navigate(NavigateDirection_NextSibling) }.expect("accept");
        let cancel = unsafe { accept.Navigate(NavigateDirection_NextSibling) }.expect("cancel");
        assert!(unsafe { cancel.Navigate(NavigateDirection_NextSibling) }.is_err());

        let edit_simple: IRawElementProviderSimple = edit.cast().unwrap();
        let aid = unsafe { edit_simple.GetPropertyValue(UIA_AutomationIdPropertyId) }.unwrap();
        assert_eq!(aid.to_string(), "1001");

        let val: IValueProvider = edit.cast().unwrap();
        assert_eq!(unsafe { val.Value() }.unwrap().to_string(), "initial.txt");
        let wide = crate::wide::wide("report.pdf");
        unsafe { val.SetValue(PCWSTR(wide.as_ptr())) }.unwrap();
        assert_eq!(unsafe { val.Value() }.unwrap().to_string(), "report.pdf");
        assert_eq!(
            rx.try_recv().unwrap(),
            PickerUiaCmd::SetName("report.pdf".into())
        );

        let accept_inv: IInvokeProvider = accept.cast().unwrap();
        unsafe { accept_inv.Invoke() }.unwrap();
        assert_eq!(rx.try_recv().unwrap(), PickerUiaCmd::Accept);

        let cancel_inv: IInvokeProvider = cancel.cast().unwrap();
        unsafe { cancel_inv.Invoke() }.unwrap();
        assert_eq!(rx.try_recv().unwrap(), PickerUiaCmd::Cancel);
    }

    #[test]
    fn subclass_answers_wm_getobject_and_releases_callback_on_drop() {
        unsafe extern "system" fn test_wnd_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap();
            let cls = crate::wide::wide("RfPickerUiaTestCls");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(test_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: PCWSTR(cls.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                Default::default(),
                PCWSTR(cls.as_ptr()),
                PCWSTR(cls.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                400,
                300,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .expect("test window");
            let (tx, rx) = mpsc::channel();
            let handle = attach(
                hwnd.0 as isize,
                PickerUiaConfig {
                    title: "Save".into(),
                    edit_label: "File name:".into(),
                    ok_label: "Save".into(),
                    cancel_label: "Cancel".into(),
                    initial_name: "a.txt".into(),
                },
                move |cmd| {
                    let _ = tx.send(cmd);
                },
            )
            .expect("attach");
            let res = SendMessageW(
                hwnd,
                WM_GETOBJECT,
                Some(WPARAM(0)),
                Some(LPARAM(UiaRootObjectId as isize)),
            );
            assert_ne!(res.0, 0, "WM_GETOBJECT should return a UIA provider");
            drop(handle);
            assert!(
                matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)),
                "dropping handle must close the command channel"
            );
            let _ = DestroyWindow(hwnd);
        }
    }
}
