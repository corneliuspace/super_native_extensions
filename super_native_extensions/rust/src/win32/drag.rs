use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    mem::size_of,
    rc::{Rc, Weak},
    sync::Once,
};

use irondash_engine_context::EngineContext;
use irondash_message_channel::{Late, Value};
use irondash_run_loop::RunLoop;
use windows::{
    core::{implement, w},
    Win32::{
        Foundation::{
            BOOL, COLORREF, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS,
            HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, S_OK, WPARAM,
        },
        Graphics::Gdi::{
            CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
            AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, HGDIOBJ,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Ole::{DoDragDrop, IDropSource, IDropSource_Impl, DROPEFFECT, DROPEFFECT_NONE},
            SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, RegisterClassExW,
            SetWindowPos, ShowWindow, UpdateLayeredWindow, HMENU, HTTRANSPARENT, HWND_TOPMOST,
            MA_NOACTIVATE, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SW_HIDE,
            SW_SHOWNOACTIVATE, ULW_ALPHA, WM_DPICHANGED, WM_MOUSEACTIVATE, WM_NCHITTEST,
            WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
};

use crate::{
    api_model::{DataProviderId, DragConfiguration, DragRequest, DropOperation, ImageData, Point},
    drag_manager::{
        DataProviderEntry, DragSessionId, PlatformDragContextDelegate, PlatformDragContextId,
    },
    error::{NativeExtensionsError, NativeExtensionsResult},
    log::OkLog,
    platform_impl::platform::data_object::DataObject,
    shadow::WithShadow,
};

use super::{
    common::image_data_to_premultiplied_hbitmap,
    data_object::DataObjectExt,
    drag_common::DropOperationExt,
};

struct DragSession {
    id: DragSessionId,
    configuration: DragConfiguration,
}

pub struct PlatformDragContext {
    id: PlatformDragContextId,
    _view: HWND,
    delegate: Weak<dyn PlatformDragContextDelegate>,
    weak_self: Late<Weak<Self>>,
    current_session: RefCell<Option<DragSession>>,
}

static REGISTER_PREVIEW_CLASS: Once = Once::new();
const PREVIEW_CLASS_NAME: windows::core::PCWSTR = w!("SuperNativeExtensionsDragPreview");

unsafe extern "system" fn drag_preview_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // Prevent PerMonitorV2 from rescaling the layered bitmap across monitors.
        WM_DPICHANGED => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct DragPreviewWindow {
    hwnd: Cell<HWND>,
    offset: POINT,
    last_pos: Cell<POINT>,
}

impl DragPreviewWindow {
    fn create(image: &ImageData, offset: POINT) -> NativeExtensionsResult<Rc<Self>> {
        let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None)? }.into();
        REGISTER_PREVIEW_CLASS.call_once(|| {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(drag_preview_wnd_proc),
                hInstance: hinstance,
                lpszClassName: PREVIEW_CLASS_NAME,
                ..Default::default()
            };
            unsafe {
                RegisterClassExW(&wc);
            }
        });

        let hbitmap = image_data_to_premultiplied_hbitmap(image)?;

        let mut cursor_pos = POINT::default();
        unsafe { GetCursorPos(&mut cursor_pos as *mut _).ok_log() };
        let x = cursor_pos.x - offset.x;
        let y = cursor_pos.y - offset.y;

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE,
                PREVIEW_CLASS_NAME,
                w!(""),
                WS_POPUP,
                x,
                y,
                image.width,
                image.height,
                HWND(0),
                HMENU(0),
                hinstance,
                None,
            )
        };

        if hwnd.0 == 0 {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(hbitmap.0));
            }
            return Err(windows::core::Error::from_win32().into());
        }

        unsafe {
            let screen_dc = GetDC(HWND(0));
            let mem_dc = CreateCompatibleDC(screen_dc);
            let old_obj = SelectObject(mem_dc, HGDIOBJ(hbitmap.0));

            let dst_pt = POINT { x, y };
            let size = SIZE {
                cx: image.width,
                cy: image.height,
            };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };

            let update_res = UpdateLayeredWindow(
                hwnd,
                screen_dc,
                Some(&dst_pt),
                Some(&size),
                mem_dc,
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );

            SelectObject(mem_dc, old_obj);
            let _ = DeleteDC(mem_dc);
            ReleaseDC(HWND(0), screen_dc);
            let _ = DeleteObject(HGDIOBJ(hbitmap.0));

            if let Err(err) = update_res {
                let _ = DestroyWindow(hwnd);
                return Err(err.into());
            }

            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }

        Ok(Rc::new(Self {
            hwnd: Cell::new(hwnd),
            offset,
            last_pos: Cell::new(cursor_pos),
        }))
    }

    fn move_to(&self, cursor_pos: POINT) {
        let hwnd = self.hwnd.get();
        if hwnd.0 == 0 {
            return;
        }
        let prev = self.last_pos.get();
        if prev.x == cursor_pos.x && prev.y == cursor_pos.y {
            return;
        }
        self.last_pos.set(cursor_pos);
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                cursor_pos.x - self.offset.x,
                cursor_pos.y - self.offset.y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }

    fn hide(&self) {
        let hwnd = self.hwnd.get();
        if hwnd.0 != 0 {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
    }

    fn destroy(&self) {
        let hwnd = self.hwnd.replace(HWND(0));
        if hwnd.0 != 0 {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

impl Drop for DragPreviewWindow {
    fn drop(&mut self) {
        self.destroy();
    }
}

#[implement(IDropSource)]
pub struct DropSource {
    platform_context: Weak<PlatformDragContext>,
    last_reported_location: RefCell<Point>,
    session_id: DragSessionId,
    cancelled: Rc<Cell<bool>>,
    preview_window: Option<Rc<DragPreviewWindow>>,
}

#[allow(non_snake_case)]
impl DropSource {
    fn create(
        platform_context: Weak<PlatformDragContext>,
        session_id: DragSessionId,
        cancelled: Rc<Cell<bool>>,
        preview_window: Option<Rc<DragPreviewWindow>>,
    ) -> IDropSource {
        Self {
            platform_context,
            session_id,
            last_reported_location: RefCell::new(Point::default()),
            cancelled,
            preview_window,
        }
        .into()
    }
}

#[allow(non_snake_case)]
impl IDropSource_Impl for DropSource {
    fn QueryContinueDrag(
        &self,
        fescapepressed: BOOL,
        grfkeystate: MODIFIERKEYS_FLAGS,
    ) -> windows::core::HRESULT {
        if fescapepressed.as_bool() {
            if let Some(preview) = &self.preview_window {
                preview.hide();
            }
            self.cancelled.replace(true);
            DRAGDROP_S_CANCEL
        } else if grfkeystate.0 & MK_LBUTTON.0 == 0 {
            if let Some(preview) = &self.preview_window {
                preview.hide();
            }
            DRAGDROP_S_DROP
        } else {
            let mut cursor_pos = POINT::default();
            unsafe { GetCursorPos(&mut cursor_pos as *mut _).ok_log() };
            if let Some(preview) = &self.preview_window {
                preview.move_to(cursor_pos);
            }
            if let Some(context) = self.platform_context.upgrade() {
                if let Some(delegate) = context.delegate.upgrade() {
                    let location = Point {
                        x: cursor_pos.x as f64,
                        y: cursor_pos.y as f64,
                    };
                    if *self.last_reported_location.borrow() != location {
                        delegate.drag_session_did_move_to_location(
                            context.id,
                            self.session_id,
                            location.clone(),
                        );
                        self.last_reported_location.replace(location);
                    }
                }
            }
            S_OK
        }
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> windows::core::HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

impl PlatformDragContext {
    pub fn new(
        id: PlatformDragContextId,
        engine_handle: i64,
        delegate: Weak<dyn PlatformDragContextDelegate>,
    ) -> NativeExtensionsResult<Self> {
        let view = EngineContext::get()?.get_flutter_view(engine_handle)?;

        Ok(Self {
            id,
            _view: HWND(view),
            delegate,
            weak_self: Late::new(),
            current_session: RefCell::new(None),
        })
    }

    pub fn assign_weak_self(&self, weak_self: Weak<Self>) {
        self.weak_self.set(weak_self);
    }

    pub fn needs_combined_drag_image() -> bool {
        true
    }

    pub async fn start_drag(
        &self,
        request: DragRequest,
        providers: HashMap<DataProviderId, DataProviderEntry>,
        session_id: DragSessionId,
    ) -> NativeExtensionsResult<()> {
        let weak_self = self.weak_self.clone();
        RunLoop::current()
            .schedule_next(move || {
                if let Some(this) = weak_self.upgrade() {
                    this._start_drag(request, providers, session_id).ok_log();
                }
            })
            .detach();
        Ok(())
    }

    pub fn _start_drag(
        &self,
        request: DragRequest,
        mut providers: HashMap<DataProviderId, DataProviderEntry>,
        session_id: DragSessionId,
    ) -> NativeExtensionsResult<()> {
        let providers: Vec<_> = request
            .configuration
            .items
            .iter()
            .map(|item| {
                let entry = providers
                    .remove(&item.data_provider_id)
                    .expect("Missing data provider entry");
                (entry.provider, entry.handle)
            })
            .collect();

        let drag_image = &request.combined_drag_image.ok_or_else(|| {
            NativeExtensionsError::OtherError("Missing combined drag image".into())
        })?;

        let drag_image = drag_image.with_shadow(10);

        let data_object = DataObject::create(providers);
        let device_pixel_ratio = drag_image.image_data.device_pixel_ratio.unwrap_or(1.0);
        let point_in_rect = Point {
            x: (request.position.x - drag_image.rect.x) * device_pixel_ratio,
            y: (request.position.y - drag_image.rect.y) * device_pixel_ratio,
        };
        let preview_offset = POINT {
            x: point_in_rect.x as i32,
            y: point_in_rect.y as i32,
        };
        let preview_window = if drag_image.image_data.width > 0 && drag_image.image_data.height > 0 {
            DragPreviewWindow::create(&drag_image.image_data, preview_offset).ok_log()
        } else {
            None
        };

        let mut allowed_effects: u32 = 0;
        for operation in &request.configuration.allowed_operations {
            allowed_effects |= operation.to_platform().0;
        }

        self.current_session.replace(Some(DragSession {
            id: session_id,
            configuration: request.configuration,
        }));

        let cancelled = Rc::new(Cell::new(false));
        let drop_source = DropSource::create(
            self.weak_self.clone(),
            session_id,
            cancelled.clone(),
            preview_window.clone(),
        );
        let mut effects_out = DROPEFFECT_NONE;
        unsafe {
            let _ = DoDragDrop(
                &data_object,
                &drop_source,
                DROPEFFECT(allowed_effects),
                &mut effects_out as *mut DROPEFFECT,
            );
        }

        if let Some(preview) = preview_window {
            preview.destroy();
        }

        // Yield briefly after DoDragDrop returns so the run loop can flush
        // any pending cross-process COM messages from other running instances
        // before we notify Dart that the drag session ended. Without this,
        // the STA lock is released but other instances' queued COM messages
        // haven't been processed yet, causing the next drag to deadlock.
        RunLoop::current().schedule_next(move || {}).detach();

        // Data source might be still in use through IDataObjectAsyncCapability,
        // but we want to let user know that drag session ended immediately.
        // COM will make sure that the data object is kept alive and when
        // deallocated we will get notification from drop notifier
        let effect = data_object.performed_drop_effect().unwrap_or(effects_out);
        if let Some(delegate) = self.delegate.upgrade() {
            let operation = DropOperation::from_platform(effect);
            let operation = if operation == DropOperation::None && cancelled.get() {
                DropOperation::UserCancelled
            } else {
                operation
            };
            delegate.drag_session_did_end_with_operation(self.id, session_id, operation);
            for c in delegate.get_platform_drop_contexts() {
                c.local_dragging_did_end()?;
            }
        }
        self.current_session.replace(None);

        Ok(())
    }

    pub fn get_local_data(&self) -> Option<Vec<Value>> {
        self.current_session
            .borrow()
            .as_ref()
            .map(|s| s.configuration.get_local_data())
    }

    pub fn is_dragging_active(&self) -> bool {
        self.current_session.borrow().is_some()
    }

    pub fn get_local_data_for_session_id(
        &self,
        session_id: DragSessionId,
    ) -> NativeExtensionsResult<Vec<Value>> {
        let session = self.current_session.borrow();
        if let Some(session) = session.as_ref() {
            if session.id == session_id {
                return Ok(session.configuration.get_local_data());
            }
        }
        Err(NativeExtensionsError::DragSessionNotFound)
    }
}