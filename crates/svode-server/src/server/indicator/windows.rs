//! Win32 presentation only. The worker holds the sole stop confirmation and
//! the passive observer. The UI thread never joins or launches a server.

use super::Result;
use super::ui::{Action, Menu, MenuView, Prompt, Update};
use std::cell::{Cell, OnceCell, RefCell};
use std::io;
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{Receiver, TryRecvError};
use tokio::sync::mpsc::UnboundedSender;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{COLOR_BTNFACE, CreateFontIndirectW, DeleteObject, HFONT},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_ESCAPE, VK_RETURN},
        Shell::*,
        WindowsAndMessaging::*,
    },
};
use windows_sys::core::w;

const TRAY: u32 = WM_APP + 1;
const ICON_ID: u32 = 1;
const OPEN: usize = 10;
const SETTINGS: usize = 11;
const STOP: usize = 12;
const RETRY: usize = 13;
const CONFIRM: i32 = 14;
const KEY_SELECT: u32 = NIN_SELECT | NINF_KEY;
const CLASS: *const u16 = w!("Svode.Server.Indicator");

pub(super) fn open_desktop(settings: bool) -> Result<()> {
    let path = svode_install::windows_installed::registered_desktop_executable()?;
    Command::new(path)
        .arg(if settings {
            "--server-settings"
        } else {
            "--open-svode"
        })
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn tooltip(title: &str) -> [u16; 128] {
    let mut tip = [0; 128];
    for (dest, unit) in tip.iter_mut().take(127).zip(title.encode_utf16()) {
        *dest = unit;
    }
    tip
}

// TrackPopupMenu owns the keyboard selection. Keep its command items and
// update just the disabled prefix and command availability in place.
fn update_popup(popup: HMENU, before: &MenuView, after: &MenuView) {
    // SAFETY: called synchronously in the menu loop, before DestroyMenu.
    unsafe {
        for (index, row) in after.rows.iter().enumerate() {
            if index >= before.rows.len() {
                InsertMenuW(
                    popup,
                    index as u32,
                    MF_BYPOSITION | MF_GRAYED,
                    0,
                    wide(row).as_ptr(),
                );
            } else if before.rows[index] != *row {
                ModifyMenuW(
                    popup,
                    index as u32,
                    MF_BYPOSITION | MF_GRAYED,
                    0,
                    wide(row).as_ptr(),
                );
            }
        }
        for index in (after.rows.len()..before.rows.len()).rev() {
            RemoveMenu(popup, index as u32, MF_BYPOSITION);
        }
        if before.retry != after.retry {
            if after.retry {
                InsertMenuW(
                    popup,
                    after.rows.len() as u32,
                    MF_BYPOSITION | MF_STRING,
                    RETRY,
                    wide(after.labels.retry).as_ptr(),
                );
            } else {
                RemoveMenu(popup, RETRY as u32, MF_BYCOMMAND);
            }
        }
        if before.stop != after.stop {
            EnableMenuItem(
                popup,
                STOP as u32,
                MF_BYCOMMAND | if after.stop { MF_ENABLED } else { MF_GRAYED },
            );
        }
    }
}

thread_local! {
    static UI: OnceCell<Indicator> = const { OnceCell::new() };
}

struct Indicator {
    window: HWND,
    icon: Option<NOTIFYICONDATAW>,
    taskbar_created: u32,
    icon_present: Cell<bool>,
    icon_label: Cell<&'static str>,
    actions: UnboundedSender<Action>,
    updates: Receiver<Update>,
    menu: RefCell<Menu>,
    // TrackPopupMenu pumps nested messages. Never hold a borrow across it.
    tracking: Cell<Option<HMENU>>,
    pending_menu: Cell<bool>,
    anchor: Cell<Option<POINT>>,
    dialog: Cell<Option<Dialog>>,
    exiting: Cell<bool>,
}

#[derive(Clone, Copy)]
struct Dialog {
    id: Option<u64>,
    text: HWND,
    cancel: HWND,
    confirm: HWND,
    font: HFONT,
}

impl Indicator {
    fn install_icon(&self) {
        let Some(mut icon) = self.icon else { return };
        icon.szTip = tooltip(self.icon_label.get());
        let icon = &icon;
        // SAFETY: the icon and the receiving HWND live for the complete event loop.
        unsafe {
            if Shell_NotifyIconW(NIM_ADD, icon) != 0 || Shell_NotifyIconW(NIM_MODIFY, icon) != 0 {
                if Shell_NotifyIconW(NIM_SETVERSION, icon) != 0 {
                    self.icon_present.set(true);
                } else {
                    Shell_NotifyIconW(NIM_DELETE, icon);
                }
            }
        }
    }

    fn update_icon(&self, title: &'static str) {
        if self.icon_label.replace(title) == title {
            return;
        }
        if let Some(mut icon) = self.icon {
            icon.uFlags = NIF_TIP | NIF_SHOWTIP;
            icon.szTip = tooltip(title);
            // SAFETY: the shell copies this title synchronously.
            if unsafe { Shell_NotifyIconW(NIM_MODIFY, &icon) } == 0 {
                self.icon_present.set(false);
            }
        }
    }

    fn quit(&self) {
        self.exiting.set(true);
        // SAFETY: the main thread owns the menu loop and message queue.
        unsafe {
            if self.tracking.get().is_some() {
                EndMenu();
            }
            PostQuitMessage(0);
        }
    }

    fn send(&self, action: Action) {
        if self.actions.send(action).is_err() {
            self.quit();
        }
    }

    fn refresh(&self) {
        self.send(Action::Refresh);
    }

    fn request_menu(&self) {
        if self.dialog.get().is_some() {
            // SAFETY: this thread owns the visible confirmation.
            unsafe { SetForegroundWindow(self.window) };
        } else if self.tracking.get().is_none() {
            self.pending_menu.set(true);
            self.refresh();
        }
    }

    fn tick(&self) {
        let mut received = false;
        loop {
            match self.updates.try_recv() {
                Ok(Update::Menu {
                    summary,
                    icon,
                    reveal,
                }) => {
                    received = true;
                    self.update_icon(icon);
                    let previous = self.menu.borrow().render();
                    self.menu.borrow_mut().summary = summary;
                    if let Some(popup) = self.tracking.get() {
                        let next = self.menu.borrow().render();
                        update_popup(popup, &previous, &next);
                    } else if reveal && self.dialog.get().is_none() {
                        self.pending_menu.set(true);
                    }
                }
                Ok(Update::Dialog { id, prompt }) => self.show_dialog(id, prompt),
                Ok(Update::Dismiss) => self.dismiss(),
                Err(TryRecvError::Disconnected) => return self.quit(),
                Err(TryRecvError::Empty) => break,
            }
        }
        if received
            && self.pending_menu.get()
            && self.tracking.get().is_none()
            && self.dialog.get().is_none()
        {
            self.pending_menu.set(false);
            self.menu.borrow_mut().open();
            let view = self.menu.borrow().render();
            self.update_icon(view.labels.icon);
            self.popup(view);
        }
    }

    fn popup(&self, view: MenuView) {
        let MenuView {
            rows,
            retry,
            stop,
            labels,
        } = view;
        // SAFETY: AppendMenuW copies each terminated string. The menu is
        // owned until the synchronous popup returns, including nested ticks.
        unsafe {
            let popup = CreatePopupMenu();
            if popup.is_null() {
                return self.quit();
            }
            for row in rows {
                AppendMenuW(popup, MF_GRAYED, 0, wide(&row).as_ptr());
            }
            if retry {
                AppendMenuW(popup, MF_STRING, RETRY, wide(labels.retry).as_ptr());
            }
            AppendMenuW(popup, MF_SEPARATOR, 0, null());
            AppendMenuW(popup, MF_STRING, OPEN, wide(labels.open).as_ptr());
            AppendMenuW(popup, MF_STRING, SETTINGS, wide(labels.settings).as_ptr());
            AppendMenuW(popup, MF_SEPARATOR, 0, null());
            AppendMenuW(
                popup,
                if stop { MF_STRING } else { MF_GRAYED },
                STOP,
                wide(labels.stop).as_ptr(),
            );
            let point = self.anchor.get().unwrap_or_else(|| {
                let mut point = POINT::default();
                GetCursorPos(&mut point);
                point
            });
            self.anchor.set(Some(point));
            SetForegroundWindow(self.window);
            self.tracking.set(Some(popup));
            let choice = TrackPopupMenu(
                popup,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                0,
                self.window,
                null(),
            ) as usize;
            self.tracking.set(None);
            DestroyMenu(popup);
            PostMessageW(self.window, WM_NULL, 0, 0);
            if self.exiting.get() || self.pending_menu.get() || self.dialog.get().is_some() {
                return;
            }
            self.anchor.set(None);
            let current = self.menu.borrow().render();
            match choice {
                OPEN => self.send(Action::Open),
                SETTINGS => self.send(Action::Settings),
                STOP if current.stop => self.send(Action::Stop),
                RETRY if current.retry => self.request_menu(),
                _ => self.restore_focus(),
            }
        }
    }

    fn restore_focus(&self) {
        if let Some(icon) = &self.icon {
            // SAFETY: the Shell refers to the same icon registered by install_icon.
            unsafe { Shell_NotifyIconW(NIM_SETFOCUS, icon) };
        } else {
            self.quit();
        }
    }

    fn dismiss(&self) {
        if let Some(dialog) = self.dialog.take() {
            // SAFETY: all controls are children owned by this UI thread. Drop
            // the font only after the last control using it has been destroyed.
            unsafe {
                ShowWindow(self.window, SW_HIDE);
                for child in [dialog.text, dialog.cancel, dialog.confirm] {
                    if !child.is_null() {
                        DestroyWindow(child);
                    }
                }
                if !dialog.font.is_null() {
                    DeleteObject(dialog.font);
                }
            }
        }
    }

    fn finish_dialog(&self, confirmed: bool) {
        let Some(dialog) = self.dialog.get() else {
            return;
        };
        self.dismiss();
        if let Some(id) = dialog.id {
            if confirmed {
                self.send(Action::Confirm(id));
                return;
            }
            self.send(Action::Cancel(id));
        }
        self.restore_focus();
    }

    fn show_dialog(&self, id: Option<u64>, prompt: Prompt) {
        let body = match prompt.work {
            Some(work) => format!("{}\n\n{work}", prompt.message),
            None => prompt.message,
        };
        self.dismiss();
        self.pending_menu.set(false);
        // SAFETY: all controls are standard system classes. Win32 copies the
        // UTF-16 captions before returning. Only our event thread uses them.
        unsafe {
            if self.tracking.get().is_some() {
                EndMenu();
            }
            let mut metrics = NONCLIENTMETRICSW {
                cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
                ..Default::default()
            };
            SystemParametersInfoW(
                SPI_GETNONCLIENTMETRICS,
                metrics.cbSize,
                (&raw mut metrics).cast(),
                0,
            );
            let font = CreateFontIndirectW(&metrics.lfMessageFont);
            let mut area = RECT::default();
            GetClientRect(self.window, &mut area);
            let width = area.right;
            let height = area.bottom;
            let child = |class, caption: &str, style, x, y, w, h, control: i32| {
                let hwnd = CreateWindowExW(
                    0,
                    class,
                    wide(caption).as_ptr(),
                    WS_VISIBLE | WS_CHILD | WS_TABSTOP | style,
                    x,
                    y,
                    w,
                    h,
                    self.window,
                    control as HMENU,
                    GetModuleHandleW(null()),
                    null(),
                );
                SendMessageW(hwnd, WM_SETFONT, font as usize, 1);
                hwnd
            };
            let body = body.replace('\n', "\r\n");
            let text = child(
                w!("EDIT"),
                &body,
                WS_VSCROLL | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32,
                16,
                16,
                width - 32,
                height - 80,
                5,
            );
            let confirm = if id.is_some() {
                child(
                    w!("BUTTON"),
                    prompt.confirm,
                    BS_PUSHBUTTON as u32,
                    width - 200,
                    height - 48,
                    184,
                    32,
                    CONFIRM,
                )
            } else {
                null_mut()
            };
            let cancel = child(
                w!("BUTTON"),
                if id.is_some() {
                    prompt.cancel
                } else {
                    prompt.ok
                },
                BS_DEFPUSHBUTTON as u32,
                width - if id.is_some() { 336 } else { 144 },
                height - 48,
                128,
                32,
                IDCANCEL,
            );
            self.dialog.set(Some(Dialog {
                id,
                text,
                cancel,
                confirm,
                font,
            }));
            if text.is_null()
                || GetWindowTextLengthW(text) as usize != body.encode_utf16().count()
                || cancel.is_null()
                || (id.is_some() && confirm.is_null())
            {
                self.dismiss();
                return self.quit();
            }
            SetWindowTextW(self.window, wide(prompt.title).as_ptr());
            ShowWindow(self.window, SW_SHOW);
            SetForegroundWindow(self.window);
            SetFocus(cancel);
        }
    }
}

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    UI.with(|ui| {
        if let Some(app) = ui.get() {
            match message {
                WM_TIMER if wparam == 1 => app.tick(),
                WM_TIMER if wparam == 2 && !app.icon_present.get() => app.install_icon(),
                TRAY if (lparam as u32 >> 16) == ICON_ID
                    && matches!(
                        lparam as u32 & 0xffff,
                        NIN_SELECT | KEY_SELECT | WM_CONTEXTMENU
                    ) =>
                {
                    // Version 4 supplies signed virtual-screen coordinates for
                    // keyboard and mouse activation, including secondary monitors.
                    app.anchor.set(Some(POINT {
                        x: wparam as i16 as i32,
                        y: (wparam >> 16) as i16 as i32,
                    }));
                    app.request_menu()
                }
                WM_COMMAND if wparam as i32 == IDCANCEL => app.finish_dialog(false),
                WM_COMMAND
                    if wparam as i32 == CONFIRM
                        && app.dialog.get().is_some_and(|dialog| {
                            dialog.confirm == lparam as HWND && lparam != 0
                        }) =>
                {
                    app.finish_dialog(true)
                }
                WM_CLOSE => app.finish_dialog(false),
                WM_POWERBROADCAST
                    if matches!(wparam as u32, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND) =>
                {
                    app.refresh();
                    return 1;
                }
                _ if message == app.taskbar_created => {
                    app.icon_present.set(false);
                    app.install_icon();
                }
                // SAFETY: forward unhandled messages with their original arguments.
                _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
            }
            return 0;
        }
        // SAFETY: creation messages arrive before the UI state is published.
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    })
}

pub(super) fn run(
    menu: Menu,
    resident: bool,
    actions: UnboundedSender<Action>,
    updates: Receiver<Update>,
) -> Result<()> {
    // SAFETY: HWND, class name, callback and icon all live on this thread
    // through the message loop. The hidden top-level tool window receives
    // TaskbarCreated after Explorer restarts but never gains a taskbar button.
    unsafe {
        let class = WNDCLASSW {
            hInstance: GetModuleHandleW(null()),
            lpszClassName: CLASS,
            lpfnWndProc: Some(procedure),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_BTNFACE + 1) as _,
            ..Default::default()
        };
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        if taskbar_created == 0 || RegisterClassW(&class) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut area = RECT::default();
        if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut area).cast(), 0) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let width = (area.right - area.left).min(540);
        let height = (area.bottom - area.top).min(360);
        let window = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS,
            wide(menu.labels.icon).as_ptr(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            (area.left + area.right - width) / 2,
            (area.top + area.bottom - height) / 2,
            width,
            height,
            null_mut(),
            null_mut(),
            class.hInstance,
            null(),
        );
        if window.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let icon = if resident {
            // A PNG resource in CreateIconFromResourceEx needs DWORD alignment.
            const PNG: &[u8] =
                include_bytes!("../../../../../apps/desktop/src-tauri/icons/32x32.png");
            #[repr(align(4))]
            struct Resource([u8; PNG.len()]);
            static IMAGE: Resource = Resource(*include_bytes!(
                "../../../../../apps/desktop/src-tauri/icons/32x32.png"
            ));
            let handle = CreateIconFromResourceEx(
                IMAGE.0.as_ptr(),
                IMAGE.0.len() as u32,
                1,
                0x30000,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_DEFAULTCOLOR,
            );
            if handle.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            Some(NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: window,
                uID: ICON_ID,
                uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
                uCallbackMessage: TRAY,
                hIcon: handle,
                Anonymous: NOTIFYICONDATAW_0 {
                    uVersion: NOTIFYICON_VERSION_4,
                },
                ..Default::default()
            })
        } else {
            None
        };
        UI.with(|ui| -> Result<()> {
            let app = ui.get_or_init(|| Indicator {
                window,
                icon,
                taskbar_created,
                icon_present: Cell::new(false),
                icon_label: Cell::new(menu.labels.icon),
                actions,
                updates,
                menu: RefCell::new(menu),
                tracking: Cell::new(None),
                pending_menu: Cell::new(false),
                anchor: Cell::new(None),
                dialog: Cell::new(None),
                exiting: Cell::new(false),
            });
            app.install_icon();
            if SetTimer(window, 1, 60, None) == 0 || SetTimer(window, 2, 2000, None) == 0 {
                return Err(io::Error::last_os_error().into());
            }
            let mut message = MSG::default();
            let result = loop {
                match GetMessageW(&mut message, null_mut(), 0, 0) {
                    -1 => break Err(io::Error::last_os_error().into()),
                    0 => break Ok(()),
                    _ => {}
                }
                if let Some(dialog) = app.dialog.get() {
                    if message.message == WM_KEYDOWN {
                        match message.wParam as u16 {
                            VK_ESCAPE => {
                                app.finish_dialog(false);
                                continue;
                            }
                            VK_RETURN => {
                                app.finish_dialog(
                                    !dialog.confirm.is_null() && GetFocus() == dialog.confirm,
                                );
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if IsDialogMessageW(window, &message) != 0 {
                        continue;
                    }
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            };
            app.dismiss();
            if let Some(icon) = &app.icon {
                Shell_NotifyIconW(NIM_DELETE, icon);
                DestroyIcon(icon.hIcon);
            }
            DestroyWindow(window);
            result
        })
    }
}
