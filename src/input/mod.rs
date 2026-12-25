use std::any::Any;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use calloop::timer::{TimeoutAction, Timer};
use calloop::RegistrationToken;
use input::event::gesture::GestureEventCoordinates as _;
use niri_config::{
    Action, Bind, Binds, BoundAction, Config, Key, ModKey, Modifiers, MruDirection, MruFilter,
    MruScope, SwitchBinds, Trigger, WorkspaceReference,
};
use niri_ipc::LayoutSwitchTarget;
use smithay::backend::input::{
    AbsolutePositionEvent, Axis, AxisSource, ButtonState, Device, DeviceCapability, Event,
    GestureBeginEvent, GestureEndEvent, GesturePinchUpdateEvent as _, GestureSwipeUpdateEvent as _,
    InputEvent, InputTime, KeyState, KeyboardKeyEvent, Keycode, MouseButton, PointerAxisEvent,
    PointerButtonEvent, PointerMotionEvent, ProximityState, Switch, SwitchState, SwitchToggleEvent,
    TabletToolButtonEvent, TabletToolEvent, TabletToolProximityEvent, TabletToolTipEvent,
    TabletToolTipState, TouchEvent,
};
use smithay::backend::libinput::LibinputInputBackend;
use smithay::desktop::layer_map_for_output;
use smithay::input::dnd::DnDGrab;
use smithay::input::keyboard::{
    keysyms, FilterResult, KeyboardSource, Keysym, Layout, ModifiersState,
};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, CursorIcon, CursorImageStatus, Focus, GestureHoldBeginEvent,
    GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
    GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent,
    GrabStartData as PointerGrabStartData, MotionEvent, PointerGrab, RelativeMotionEvent,
};
use smithay::input::tablet::tool::GrabStartData as TabletToolGrabStartData;
use smithay::input::tablet::{TabletDescriptor, TabletSeatHandler, TabletSeatTrait};
use smithay::input::touch::{
    DownEvent, GrabStartData as TouchGrabStartData, MotionEvent as TouchMotionEvent, UpEvent,
};
use smithay::input::{tablet, SeatHandler};
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_data_source::WlDataSource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Transform, SERIAL_COUNTER};
use smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor;
use smithay::wayland::pointer_constraints::{with_pointer_constraint, PointerConstraint};
use smithay::wayland::shell::wlr_layer::{self, Layer};
use smithay::wayland::virtual_keyboard::VirtualKeyboardDevice;
use touch_overview_grab::TouchOverviewGrab;

use self::move_grab::MoveGrab;
use self::pick_color_grab::PickColorGrab;
use self::pick_window_grab::PickWindowGrab;
use self::resize_grab::ResizeGrab;
use self::spatial_movement_grab::SpatialMovementGrab;
#[cfg(feature = "dbus")]
use crate::dbus::freedesktop_a11y::KbMonBlock;
#[cfg(feature = "dbus")]
use crate::dbus::gnome_shell::GlobalShortcutsPortalBinds;
use crate::input::click_grab::ClickGrab;
use crate::layout::scrolling::ScrollDirection;
use crate::layout::zoom::{ZoomSnapshot, ZOOM_SNAP_TO_ONE_EPSILON};
use crate::layout::{ActivateWindow, LayoutElement as _};
use crate::niri::{CastTarget, Niri, PointerVisibility, State};
use crate::protocols::xx_hotkey::XxHotkeyManagerState;
use crate::ui::mru::{WindowMru, WindowMruUi};
use crate::ui::screenshot_editor::EditorOutcome;
use crate::ui::screenshot_ui::{EditorCommand, ScreenshotUi};
use crate::utils::screenshot::ExportRequest;
use crate::utils::view::ViewportTransform;
use crate::utils::{center, get_monotonic_time, with_toplevel_role, CastSessionId, ResizeEdge};
use crate::window::mapped::MappedId;
use crate::window::Mapped;

pub mod backend_ext;
pub mod click_grab;
pub mod move_grab;
pub mod pick_color_grab;
pub mod pick_window_grab;
pub(crate) mod region_selection;
pub mod resize_grab;
pub mod scroll_swipe_gesture;
pub mod scroll_tracker;
pub mod spatial_movement_grab;
pub mod swipe_tracker;
pub mod touch_overview_grab;

use backend_ext::{NiriInputBackend as InputBackend, NiriInputDevice as _};
pub const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(400);

/// An active `zoom-hold` session.
///
/// Created when a `zoom-hold` bind press is executed and owned by the bind key
/// and output resolved at that moment. Releasing the bind animates the saved
/// zoom state back on the owning output.
#[derive(Debug, Clone)]
pub struct ZoomHoldState {
    /// The bind key whose release ends the hold (`None` for IPC calls).
    pub owner: Option<Key>,
    /// The output the hold applies to, fixed at press time.
    pub output: Output,
    /// The zoom state to restore on release.
    pub previous: ZoomSnapshot,
    /// Base lock state without either temporary hold override.
    ///
    /// Present only when this hold engaged the lock. Overlapping holds on the
    /// same output share this base; releasing one retains the other override.
    pub lock_base: Option<bool>,
}

/// An active momentary `zoom-lock-hold` session.
///
/// Created when a `zoom-lock-hold` bind press is executed and owned by the
/// bind key and output resolved at that moment. Releasing the bind removes its
/// override, preserving another hold or restoring the base lock.
#[derive(Debug, Clone)]
pub struct ZoomLockHoldState {
    /// The bind key whose release ends the hold (`None` for IPC calls).
    pub owner: Option<Key>,
    /// The output the hold applies to, fixed at press time.
    pub output: Output,
    /// Base lock state without either temporary hold override.
    pub lock_base: bool,
    /// The temporary value selected by this hold, independent of its base.
    pub locked: bool,
}

/// Routing state of a compositor-owned touchpad pinch gesture.
///
/// The Wayland pinch protocol requires a `begin → update* → end` sequence, so
/// a gesture is claimed only at begin time and a claimed sequence is never
/// partially forwarded: once the compositor owns a sequence, its remaining
/// events are consumed until the physical end.
///
/// `device_id` identifies the owning input device so that a concurrent pinch
/// sequence from another device still reaches clients.
#[derive(Debug, Clone)]
pub enum ZoomPinchRouting {
    /// The gesture currently drives the desktop zoom of `output`.
    Active {
        /// The output whose zoom the gesture controls, fixed at begin.
        output: Output,
        /// `Device::id()` of the touchpad that owns the sequence.
        device_id: String,
    },
    /// The gesture was claimed but can no longer control the zoom (the
    /// session locked, the Overview opened, an explicit zoom action took
    /// over, the owner output was removed, …). The client never saw the
    /// begin, so the remaining updates and the end are swallowed.
    Swallowing {
        /// `Device::id()` of the touchpad that owns the sequence.
        device_id: String,
    },
}

impl ZoomPinchRouting {
    /// `Device::id()` of the touchpad that owns the routed sequence.
    pub fn device_id(&self) -> &str {
        match self {
            ZoomPinchRouting::Active { device_id, .. }
            | ZoomPinchRouting::Swallowing { device_id } => device_id,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TabletData {
    pub aspect_ratio: f64,
}
struct AbsoluteLocation {
    display: Point<f64, Logical>,
    content: Point<f64, Logical>,
    output: Option<Output>,
}

pub enum AnyStartData<D: SeatHandler + TabletSeatHandler> {
    Pointer(PointerGrabStartData<D>),
    Touch(TouchGrabStartData<D>),
    TabletTool(TabletToolGrabStartData<D>),
}

impl<D: SeatHandler + TabletSeatHandler> AnyStartData<D> {
    pub fn location(&self) -> Point<f64, Logical> {
        match self {
            AnyStartData::Pointer(x) => x.location,
            AnyStartData::Touch(x) => x.location,
            AnyStartData::TabletTool(x) => x.location,
        }
    }

    pub fn unwrap_pointer(&self) -> &PointerGrabStartData<D> {
        match self {
            AnyStartData::Pointer(x) => x,
            AnyStartData::Touch(_) | AnyStartData::TabletTool(_) => {
                panic!("start_data is not Pointer")
            }
        }
    }

    pub fn unwrap_touch(&self) -> &TouchGrabStartData<D> {
        match self {
            AnyStartData::Pointer(_) | AnyStartData::TabletTool(_) => {
                panic!("start_data is not Touch")
            }
            AnyStartData::Touch(x) => x,
        }
    }

    pub fn unwrap_tablet_tool(&self) -> &TabletToolGrabStartData<D> {
        match self {
            AnyStartData::Pointer(_) | AnyStartData::Touch(_) => {
                panic!("start_data is not TabletTool")
            }
            AnyStartData::TabletTool(x) => x,
        }
    }

    pub fn is_pointer(&self) -> bool {
        matches!(self, Self::Pointer(_))
    }

    pub fn is_touch(&self) -> bool {
        matches!(self, Self::Touch(_))
    }

    pub fn is_tablet_tool(&self) -> bool {
        matches!(self, Self::TabletTool(_))
    }
}

/// What to do with a key event that the keyboard filter looked at.
#[derive(Debug)]
enum ShouldInterceptResult {
    /// Forward the event to the focused client.
    Forward,
    /// Forward the event to the focused client, and handle the given bind.
    ForwardAndHandle(Bind),
    /// Do not forward the event, and handle the given bind.
    InterceptAndHandle(Bind),
    /// Do not forward the event, and do nothing else.
    InterceptOnly,
}

impl ShouldInterceptResult {
    pub fn should_forward(&self) -> bool {
        match self {
            ShouldInterceptResult::Forward | ShouldInterceptResult::ForwardAndHandle(_) => true,
            ShouldInterceptResult::InterceptAndHandle(_) | ShouldInterceptResult::InterceptOnly => {
                false
            }
        }
    }

    pub fn into_bind(self) -> Option<Bind> {
        match self {
            ShouldInterceptResult::ForwardAndHandle(bind)
            | ShouldInterceptResult::InterceptAndHandle(bind) => Some(bind),
            ShouldInterceptResult::Forward | ShouldInterceptResult::InterceptOnly => None,
        }
    }
}

impl State {
    pub fn process_input_event<I: InputBackend + 'static>(&mut self, event: InputEvent<I>)
    where
        I::Device: 'static, // Needed for downcasting.
    {
        let _span = tracy_client::span!("process_input_event");

        // Make sure some logic like workspace clean-up has a chance to run before doing actions.
        self.niri.advance_animations();

        if self.niri.monitors_active {
            // Notify the idle-notifier of activity.
            if should_notify_activity(&event) {
                self.niri.notify_activity();
            }
        } else {
            // Power on monitors if they were off.
            if should_activate_monitors(&event) {
                self.niri.activate_monitors(&mut self.backend);

                // Notify the idle-notifier of activity only if we're also powering on the
                // monitors.
                self.niri.notify_activity();
            }
        }

        if should_reset_pointer_inactivity_timer(&event) {
            self.niri.reset_pointer_inactivity_timer();
        }

        let hide_hotkey_overlay =
            self.niri.hotkey_overlay.is_open() && should_hide_hotkey_overlay(&event);

        let hide_exit_confirm_dialog =
            self.niri.exit_confirm_dialog.is_open() && should_hide_exit_confirm_dialog(&event);

        let mut consumed_by_a11y = false;
        use InputEvent::*;
        match event {
            DeviceAdded { device } => self.on_device_added(device),
            DeviceRemoved { device } => self.on_device_removed(device),
            Keyboard { event } => self.on_keyboard::<I>(event, &mut consumed_by_a11y),
            PointerMotion { event } => self.on_pointer_motion::<I>(event),
            PointerMotionAbsolute { event } => self.on_pointer_motion_absolute::<I>(event),
            PointerButton { event } => self.on_pointer_button::<I>(event),
            PointerAxis { event } => self.on_pointer_axis::<I>(event),
            TabletToolAxis { event } => self.on_tablet_tool_axis::<I>(event),
            TabletToolTip { event } => self.on_tablet_tool_tip::<I>(event),
            TabletToolProximity { event } => self.on_tablet_tool_proximity::<I>(event),
            TabletToolButton { event } => self.on_tablet_tool_button::<I>(event),
            // These are not wired in Smithay's wp_tablet implementation yet.
            TabletPadButton { event: _ } => (),
            TabletPadRing { event: _ } => (),
            TabletPadStrip { event: _ } => (),
            GestureSwipeBegin { event } => self.on_gesture_swipe_begin::<I>(event),
            GestureSwipeUpdate { event } => self.on_gesture_swipe_update::<I>(event),
            GestureSwipeEnd { event } => self.on_gesture_swipe_end::<I>(event),
            GesturePinchBegin { event } => self.on_gesture_pinch_begin::<I>(event),
            GesturePinchUpdate { event } => self.on_gesture_pinch_update::<I>(event),
            GesturePinchEnd { event } => self.on_gesture_pinch_end::<I>(event),
            GestureHoldBegin { event } => self.on_gesture_hold_begin::<I>(event),
            GestureHoldEnd { event } => self.on_gesture_hold_end::<I>(event),
            TouchDown { event } => self.on_touch_down::<I>(event),
            TouchMotion { event } => self.on_touch_motion::<I>(event),
            TouchUp { event } => self.on_touch_up::<I>(event),
            TouchCancel { event } => self.on_touch_cancel::<I>(event),
            TouchFrame { event } => self.on_touch_frame::<I>(event),
            SwitchToggle { event } => self.on_switch_toggle::<I>(event),
            Special(_) => (),
        }

        // Don't hide overlays if consumed by a11y, so that you can use the screen reader
        // navigation keys.
        if consumed_by_a11y {
            return;
        }

        // Do this last so that screenshot still gets it.
        if hide_hotkey_overlay && self.niri.hotkey_overlay.hide() {
            self.niri.queue_redraw_all();
        }

        if hide_exit_confirm_dialog && self.niri.exit_confirm_dialog.hide() {
            self.niri.queue_redraw_all();
        }
    }

    pub fn process_libinput_event(&mut self, event: &mut InputEvent<LibinputInputBackend>) {
        let _span = tracy_client::span!("process_libinput_event");

        match event {
            InputEvent::DeviceAdded { device } => {
                self.niri.devices.insert(device.clone());

                if device.has_capability(input::DeviceCapability::TabletTool) {
                    match device.size() {
                        Some((w, h)) => {
                            let aspect_ratio = w / h;
                            let data = TabletData { aspect_ratio };
                            self.niri.tablets.insert(device.clone(), data);
                        }
                        None => {
                            warn!("tablet tool device has no size");
                        }
                    }
                }

                if device.has_capability(input::DeviceCapability::Keyboard) {
                    if let Some(led_state) = self
                        .niri
                        .seat
                        .get_keyboard()
                        .map(|keyboard| keyboard.led_state())
                    {
                        device.led_update(led_state.into());
                    }
                }

                if device.has_capability(input::DeviceCapability::Touch) {
                    self.niri.touch.insert(device.clone());
                }

                apply_libinput_settings(
                    &self.niri.config.borrow().input,
                    device,
                    self.niri.touchpad_disabled_by_toggle,
                );
            }
            InputEvent::DeviceRemoved { device } => {
                self.niri.touch.remove(device);
                self.niri.tablets.remove(device);
                self.niri.devices.remove(device);
            }
            _ => (),
        }
    }

    fn on_device_added(&mut self, device: impl Device) {
        if device.has_capability(DeviceCapability::TabletTool) {
            let tablet_seat = self.niri.seat.tablet_seat();

            let desc = TabletDescriptor::from(&device);
            tablet_seat.add_wp_tablet(&self.niri.display_handle, &desc);
        }
        if device.has_capability(DeviceCapability::Touch) && self.niri.seat.get_touch().is_none() {
            self.niri.seat.add_touch();
        }
    }

    pub(crate) fn cancel_screenshot_axes_holds(&mut self) {
        if self.niri.screenshot_ui.clear_axes_holds() {
            self.niri.queue_redraw_all();
        }
    }

    fn on_device_removed(&mut self, device: impl Device) {
        // The removed device may never deliver the release that would end an
        // active zoom hold. The session does not track which device its
        // trigger came from, so any removal ends it. This is a lost-release
        // cleanup, so the restore is immediate.
        self.cancel_zoom_hold_immediate();
        self.cancel_screenshot_axes_holds();
        if self.niri.screenshot_ui.clear_move_hold() {
            self.niri.queue_redraw_all();
        }
        self.end_zoom_lock_hold();

        // The removed device may never deliver the pinch end that would
        // commit its zoom gesture. Commit it now; sequences owned by other
        // devices are unaffected.
        self.commit_zoom_pinch_for_device(&device.id());

        if device.has_capability(DeviceCapability::TabletTool) {
            let tablet_seat = self.niri.seat.tablet_seat();

            let desc = TabletDescriptor::from(&device);
            tablet_seat.remove_tablet(&desc);

            // If there are no tablets in seat we can remove all tools
            if tablet_seat.count_tablets() == 0 {
                tablet_seat.clear_tools();
            }
        }
        if device.has_capability(DeviceCapability::Touch) && self.niri.touch.is_empty() {
            self.niri.seat.remove_touch();
        }
    }

    /// Computes the rectangle that covers all outputs in global space.
    fn global_bounding_rectangle(&self) -> Option<Rectangle<i32, Logical>> {
        self.niri.global_space.outputs().fold(
            None,
            |acc: Option<Rectangle<i32, Logical>>, output| {
                self.niri
                    .global_space
                    .output_geometry(output)
                    .map(|geo| acc.map(|acc| acc.merge(geo)).unwrap_or(geo))
            },
        )
    }

    /// Computes both display-space and canonical positions for the tablet event.
    ///
    /// Output mapping follows the absolute pointer path: existing device/output mapping produces
    /// a displayed position, which is then converted to content coordinates through the effective
    /// viewport transform. Focused-window mapping is different: its target rectangle is already in
    /// content coordinates, so it must not pass through the viewport inverse.
    fn compute_tablet_location<I: InputBackend>(
        &self,
        event: &(impl Event<I> + TabletToolEvent<I>),
    ) -> Option<AbsoluteLocation>
    where
        I::Device: 'static,
    {
        let device_output = event.device().output(self);
        let device_output = device_output.filter(|output| self.niri.output_exists(output));
        let device_output = device_output.as_ref();
        let mapped_output = device_output.or_else(|| self.niri.output_for_tablet());

        let map_to_focused_window = self.niri.config.borrow().input.tablet.map_to_focused_window;
        if map_to_focused_window && self.niri.keyboard_focus.is_layout() {
            // The focused-window rectangle is already global content geometry. Keep this path
            // separate from output mapping so desktop zoom cannot be applied twice.
            let window_target = mapped_output
                .or_else(|| self.niri.layout.active_output())
                .and_then(|output| {
                    let monitor = self.niri.layout.monitor_for_output(output)?;
                    let mut rect = monitor.active_window_visual_rectangle()?;
                    let output_geo = self.niri.global_space.output_geometry(output)?;
                    rect.loc += output_geo.loc.to_f64();
                    Some((rect, output))
                });

            if let Some((target_geo, output)) = window_target {
                let content = self.compute_tablet_target_position(
                    event,
                    target_geo,
                    true,
                    1. / output.current_scale().fractional_scale(),
                    output.current_transform(),
                );
                return Some(AbsoluteLocation {
                    display: self.niri.display_position_for_content(content),
                    content,
                    output: Some(output.clone()),
                });
            }
        }

        if let Some(output) = mapped_output {
            let target_geo = self
                .niri
                .global_space
                .output_geometry(output)
                .unwrap()
                .to_f64();
            let display = self.compute_tablet_target_position(
                event,
                target_geo,
                true,
                1. / output.current_scale().fractional_scale(),
                output.current_transform(),
            );
            return Some(self.absolute_location_from_display(display, Some(output.clone())));
        }

        let target_geo = self.global_bounding_rectangle()?.to_f64();

        // FIXME: this 1 px size should ideally somehow be computed for the rightmost output
        // corresponding to the position on the right when clamping.
        let output = self.niri.global_space.outputs().next().unwrap();
        let scale = output.current_scale().fractional_scale();

        // Do not keep ratio for the unified mode as this is what OpenTabletDriver expects.
        let display = self.compute_tablet_target_position(
            event,
            target_geo,
            false,
            1. / scale,
            Transform::Normal,
        );
        Some(self.absolute_location_from_display(display, None))
    }

    /// Applies the existing tablet target mapping without desktop zoom.
    ///
    /// The target rectangle is either an output rectangle in display space or a focused-window
    /// rectangle in content space. The caller chooses which coordinate-space result it means.
    fn compute_tablet_target_position<I: InputBackend>(
        &self,
        event: &(impl Event<I> + TabletToolEvent<I>),
        target_geo: Rectangle<f64, Logical>,
        keep_ratio: bool,
        px: f64,
        transform: Transform,
    ) -> Point<f64, Logical>
    where
        I::Device: 'static,
    {
        let mut pos = {
            let size = transform.invert().transform_size(target_geo.size);
            transform.transform_point_in(event.position_transformed(size.to_i32_round()), &size)
        };

        if keep_ratio {
            pos.x /= target_geo.size.w;
            pos.y /= target_geo.size.h;

            let device = event.device();
            if let Some(device) = (&device as &dyn Any).downcast_ref::<input::Device>() {
                if let Some(data) = self.niri.tablets.get(device) {
                    // This code does the same thing as mutter with "keep aspect ratio" enabled.
                    let size = transform.invert().transform_size(target_geo.size);
                    let output_aspect_ratio = size.w / size.h;
                    let ratio = data.aspect_ratio / output_aspect_ratio;

                    if ratio > 1. {
                        pos.x *= ratio;
                    } else {
                        pos.y /= ratio;
                    }
                }
            };

            pos.x *= target_geo.size.w;
            pos.y *= target_geo.size.h;
        }

        pos.x = pos.x.clamp(0.0, target_geo.size.w - px);
        pos.y = pos.y.clamp(0.0, target_geo.size.h - px);
        pos + target_geo.loc
    }
    fn is_inhibiting_shortcuts(&self) -> bool {
        self.niri
            .keyboard_focus
            .surface()
            .and_then(|surface| {
                self.niri
                    .keyboard_shortcuts_inhibiting_surfaces
                    .get(surface)
            })
            .is_some_and(KeyboardShortcutsInhibitor::is_active)
    }

    fn on_keyboard<I: InputBackend>(
        &mut self,
        event: I::KeyboardKeyEvent,
        consumed_by_a11y: &mut bool,
    ) where
        I::Device: 'static,
    {
        let device = event.device();
        let virtual_keyboard = (&device as &dyn Any).downcast_ref::<VirtualKeyboardDevice>();

        // Restore the real keymap if required (the virtual keyboard uses its own one).
        if virtual_keyboard.is_none() {
            self.restore_configured_keymap();
        }

        // Keys from a virtual keyboard are tracked separately from the physical
        // ones, otherwise, a virtual keyboard sending a key already held by
        // another keyboard (an IME, e.g., fcitx, forwarding keys it got through its
        // grab) would release it prematurely.
        //
        // Note that keyboard shortcuts can still be pressed across multiple
        // keyboards even with this, as intended.
        let source = virtual_keyboard.map_or(KeyboardSource::MAIN, |device| device.source());

        let mod_key = self.backend.mod_key(&self.niri.config.borrow());

        let serial = SERIAL_COUNTER.next_serial();
        let time = Event::time(&event);
        let pressed = event.state() == KeyState::Pressed;

        // Stop bind key repeat on any release. This won't work 100% correctly in cases like:
        // 1. Press Mod
        // 2. Press Left (repeat starts)
        // 3. Press PgDown (new repeat starts)
        // 4. Release Left (PgDown repeat stops)
        // But it's good enough for now.
        // FIXME: handle this properly.
        if !pressed {
            if let Some(token) = self.niri.bind_repeat_timer.take() {
                self.niri.event_loop.remove(token);
            }
        }

        if pressed {
            self.hide_cursor_if_needed();
        }

        let is_inhibiting_shortcuts = self.is_inhibiting_shortcuts();

        // Accessibility modifier grabs should override XKB state changes (e.g. Caps Lock), so we
        // need to process them before keyboard.input() below.
        //
        // Other accessibility-grabbed keys should still update our XKB state, but not cause any
        // other changes.
        #[cfg(feature = "dbus")]
        let block = {
            let block = self.a11y_process_key(
                Duration::from_micros(time.micros()),
                event.key_code(),
                event.state(),
            );
            if block != KbMonBlock::Pass {
                *consumed_by_a11y = true;
            }
            // The accessibility modifier first press must not change XKB state, so we return
            // early here.
            if block == KbMonBlock::ModifierFirstPress {
                // A pending release action recorded for the key must still run.
                if !pressed {
                    if let Some(bind) = self.niri.pending_release_binds.remove(&event.key_code()) {
                        self.niri.suppressed_keys.remove(&event.key_code());
                        self.handle_bind(bind, false, time);
                    }
                }
                return;
            }
            block
        };

        // We can't use smithay's `input` here because we want to forward _and_ handle
        // events for modifier keys. This lets us do things like bind Control_L to an
        // action without confusing applications about its state.
        let keyboard = self.niri.seat.get_keyboard().unwrap();
        let Some((result, mods_changed)) = keyboard.input_intercept(
            source,
            self,
            event.key_code(),
            event.state(),
            |this, mods, keysym| {
                // Start/stop compositor-side key repeat.
                //
                // We do it here inside the input_intercept() filter closure because by now
                // input_intercept() had reconciled keys from different keyboard `source`s.
                //
                // Keys that are consumed_by_a11y don't make it to suppressed_keys,
                // so we need to check for it explicitly.
                //
                // !pressed is not strictly needed but it's good to have just in case
                // (it can only cancel an ongoing repeat).
                if !*consumed_by_a11y || !pressed {
                    // Past this point, a key press that doesn't make it to the client will end up
                    // in suppressed_keys, so we can start the compositor-side key repeat helper.
                    this.niri.key_repeat.key_event(
                        &keyboard,
                        event.key_code(),
                        event.state(),
                        time,
                        |state, key_code, time| {
                            if state.niri.suppressed_keys.contains(&key_code) {
                                return;
                            }

                            let keyboard = state.niri.seat.get_keyboard().unwrap();
                            let serial = SERIAL_COUNTER.next_serial();
                            keyboard.input_repeat(
                                state,
                                key_code,
                                serial,
                                time,
                                |_state, _mods, _keysym| FilterResult::<()>::Forward,
                            );
                        },
                    );
                }

                let key_code = keysym.raw_code();
                let modifiers = modifiers_from_state(*mods);

                // When resolving a bind, we can try three keysyms:
                // - modified: the actual final keysym we got by pressing this key
                // - raw: keysym from the 0th layer of the current layout (usually lowercase letter)
                // - raw_ascii: keysym from the same key on an ASCII layout
                // (if raw isn't ASCII itself)
                let (modified, raw, raw_ascii) = {
                    let xkb = keysym.xkb();
                    let xkb = xkb.lock().unwrap();

                    // SAFETY: xkb_state does not outlive xkb.
                    let (modified, layout) = unsafe {
                        let xkb_state = xkb.state();
                        (
                            xkb_state.key_get_one_sym(key_code),
                            Layout(xkb_state.key_get_layout(key_code)),
                        )
                    };
                    let modified = (modified != Keysym::NoSymbol).then_some(modified);

                    let raw_sym = |layout| {
                        let raw_syms = xkb.raw_syms_for_key_in_layout(key_code, layout);

                        // Match the xkb_key_get_one_sym() logic.
                        if raw_syms.len() == 1 {
                            Some(raw_syms[0])
                        } else {
                            None
                        }
                    };

                    let raw = raw_sym(layout);

                    // We include numbers and symbols too to have more binds working on us,ru and
                    // avoid some surprising behavior.
                    let is_ascii = |keysym: Keysym| {
                        keysym.key_char().is_some_and(|key| key.is_ascii_graphic())
                    };

                    let mut raw_ascii = None;

                    // Only check if raw is ASCII and not modified, so that e.g. pressing Shift
                    // does not change the fallback behavior on layouts where raw isn't ASCII but
                    // the shifted key is.
                    if !raw.is_some_and(is_ascii) {
                        // Haven't seen a latin keysym yet; try to find.
                        for layout in xkb.layouts().filter(|l| *l != layout) {
                            if let Some(raw) = raw_sym(layout) {
                                if is_ascii(raw) {
                                    raw_ascii = Some(raw);
                                    break;
                                }
                            }
                        }
                    }

                    (modified, raw, raw_ascii)
                };

                // Avoid unnecessary lookups if raw is the same as modified.
                let raw = raw.filter(|k| Some(*k) != modified);

                // We don't differentiate between raw and raw_ascii when it comes to bind handling.
                let raw = match (raw, raw_ascii) {
                    (None, None) => &[][..],
                    (None, Some(b)) => &[b][..],
                    (Some(a), None) => &[a][..],
                    (Some(a), Some(b)) => &[a, b][..],
                };

                // After updating XKB state from accessibility-grabbed keys, return right away and
                // don't handle them.
                #[cfg(feature = "dbus")]
                if block != KbMonBlock::Pass {
                    // HACK: there's a slight problem with this code. Here we filter out keys
                    // consumed by accessibility from getting sent to the Wayland client. However,
                    // the Wayland client can still receive these keys from the wl_keyboard
                    // enter/modifiers events. In particular, this can easily happen when opening
                    // the Orca actions menu with Orca + Shift + A: in most cases, when this menu
                    // opens, Shift is still held down, so the menu receives it in
                    // wl_keyboard.enter/modifiers. Then the menu won't react to Enter presses
                    // until the user taps Shift again to "release" it (since the initial Shift
                    // release will be intercepted here).
                    //
                    // I don't think there's any good way of dealing with this apart from keeping a
                    // separate xkb state for accessibility, so that we can track the pressed
                    // modifiers without accidentally leaking them to wl_keyboard.enter. So for now
                    // let's forward modifier releases to the clients here to deal with the most
                    // common case.
                    if !pressed {
                        // The accessibility handler consumes the release.
                        // So, make sure to run any pending release actions.
                        let bind = this.niri.pending_release_binds.remove(&key_code);
                        this.niri.suppressed_keys.remove(&key_code);

                        let forward = matches!(
                            modified,
                            Some(
                                Keysym::Shift_L
                                    | Keysym::Shift_R
                                    | Keysym::Control_L
                                    | Keysym::Control_R
                                    | Keysym::Super_L
                                    | Keysym::Super_R
                                    | Keysym::Alt_L
                                    | Keysym::Alt_R
                            )
                        );
                        return bind_intercept_result(bind, forward);
                    }

                    return ShouldInterceptResult::InterceptOnly;
                }

                if this.niri.exit_confirm_dialog.is_open() && pressed {
                    if modified == Some(Keysym::Return) {
                        info!("quitting after confirming exit dialog");
                        this.niri.stop_signal.stop();
                    }

                    // Don't send this press to any clients.
                    this.niri.suppressed_keys.insert(key_code);
                    return ShouldInterceptResult::InterceptOnly;
                }

                // Check if all modifiers were released while the MRU UI was open. If so, close the
                // UI (which will also transfer the focus to the current MRU UI selection).
                if this.niri.window_mru_ui.is_open() && !pressed && modifiers.is_empty() {
                    this.do_action(Action::MruConfirm, false, time);

                    // A pending release action recorded for the key must still run if it
                    // closed the MRU instead of going through the regular bind lookup.
                    return released_key_intercept_result(
                        &mut this.niri.suppressed_keys,
                        &mut this.niri.pending_release_binds,
                        key_code,
                    );
                }

                if pressed && modified == Some(Keysym::Escape) {
                    // Cancel certain grabs on Escape.
                    let pointer = this.niri.seat.get_pointer().unwrap();
                    if pointer
                        .with_grab(|_, grab| Self::grab_can_be_cancelled_with_esc(grab))
                        .unwrap_or(false)
                    {
                        pointer.unset_grab(this, serial, time);
                        this.niri.suppressed_keys.insert(key_code);
                        return ShouldInterceptResult::InterceptOnly;
                    }
                }

                if this.niri.region_selection.is_some() {
                    if pressed {
                        this.niri.suppressed_keys.insert(key_code);
                        return ShouldInterceptResult::InterceptOnly;
                    }
                    // Still deliver pending release binds (e.g. an active ZoomHold)
                    // even if region selection started while the key was held.
                    return released_key_intercept_result(
                        &mut this.niri.suppressed_keys,
                        &mut this.niri.pending_release_binds,
                        key_code,
                    );
                }

                if modified == Some(Keysym::space) {
                    this.niri.screenshot_ui.set_physical_space_down(pressed);
                }

                if pressed {
                    this.niri.cancel_interrupted_release_binds();
                }

                let is_locked = this.niri.is_locked();
                let is_in_screenshot = this.niri.screenshot_ui.is_open();
                let res = {
                    let config = this.niri.config.borrow();
                    let bindings = make_binds_iter(
                        &config,
                        &this.niri.screenshot_ui,
                        &mut this.niri.window_mru_ui,
                        &this.niri.xx_hotkey_state,
                        #[cfg(feature = "dbus")]
                        &this.niri.global_shortcuts_portal_binds,
                        this.niri.keyboard_focus.is_overview(),
                        modifiers,
                    );

                    should_intercept_key(
                        &mut this.niri.suppressed_keys,
                        &mut this.niri.pending_release_binds,
                        &this.niri.bind_cooldown_timers,
                        bindings,
                        mod_key,
                        key_code,
                        modified,
                        raw,
                        pressed,
                        modifiers,
                        this.niri.config.borrow().input.disable_power_key_handling,
                        is_inhibiting_shortcuts,
                        is_locked,
                        is_in_screenshot,
                    )
                };

                if res.should_forward() {
                    if pressed && this.handle_focus_on_type_in_overview(modified) {
                        // Update keyboard focus right away so that input_forward() below
                        // sends the key to this newly focused surface.
                        //
                        // In case of track-layout "window", this will also switch to the target
                        // layout before forwarding the key.
                        this.update_keyboard_focus();
                    }

                    // Interaction with the active window, immediately update the active window's
                    // focus timestamp without waiting for a possible pending MRU lock-in delay.
                    this.niri.mru_apply_keyboard_commit();
                }

                res
            },
        ) else {
            return;
        };

        if result.should_forward() {
            // Forward the key to client.
            keyboard.input_forward(
                self,
                event.key_code(),
                event.state(),
                serial,
                time,
                mods_changed,
            );
        } else if mods_changed {
            keyboard.advertise_modifier_state(self);
        }

        // Handle the bind, if the result came with one.
        if let Some(bind) = result.into_bind() {
            if pressed && bind.repeat {
                self.start_bind_repeat(bind.clone());
            }
            self.handle_bind(bind, pressed, time);
        }
    }

    pub(crate) fn start_bind_repeat(&mut self, bind: Bind) {
        if !bind.repeat
            || matches!(
                bind.press_action(),
                Some(
                    Action::ZoomHold(_, _)
                        | Action::ZoomLockHold
                        | Action::ScreenshotMoveSelectionHold
                        | Action::ScreenshotAxesHold
                )
            )
        {
            return;
        }

        if let Some(token) = self.niri.bind_repeat_timer.take() {
            self.niri.event_loop.remove(token);
        }

        let config = self.niri.config.borrow();
        let config = &config.input.keyboard;

        let repeat_rate = config.repeat_rate;
        if repeat_rate == 0 {
            return;
        }
        let repeat_duration = Duration::from_secs_f64(1. / f64::from(repeat_rate));

        let repeat_timer =
            Timer::from_duration(Duration::from_millis(u64::from(config.repeat_delay)));

        let token = self
            .niri
            .event_loop
            .insert_source(repeat_timer, move |_, _, state| {
                // We don't get an InputTime from the timer (only an instant). Just use now instead.
                // It should be close enough.
                let time = InputTime::now();
                state.handle_bind(bind.clone(), true, time);
                TimeoutAction::ToDuration(repeat_duration)
            })
            .unwrap();

        self.niri.bind_repeat_timer = Some(token);
    }

    fn hide_cursor_if_needed(&mut self) {
        // If the pointer is already invisible, don't reset it back to Hidden causing one frame
        // of hover.
        if !self.niri.pointer_visibility.is_visible() {
            return;
        }

        if !self.niri.config.borrow().cursor.hide_when_typing {
            return;
        }

        // niri keeps this set only while actively using a tablet, which means the cursor position
        // is likely to change almost immediately, causing pointer_visibility to just flicker back
        // and forth.
        if self.niri.tablet_cursor_location.is_some() {
            return;
        }

        self.niri.pointer_visibility = PointerVisibility::Hidden;
        self.niri.queue_redraw_all();
    }

    pub fn handle_bind(&mut self, bind: Bind, pressed: bool, time: InputTime) {
        let allowed_when_locked = bind_allowed_when_locked(&bind, pressed);
        let allowed_during_screenshot = bind_allowed_during_screenshot(&bind, pressed);

        // Check this first so that it doesn't trigger the cooldown.
        if self.niri.is_locked() && !allowed_when_locked {
            return;
        }
        if self.niri.screenshot_ui.is_open() && !allowed_during_screenshot {
            return;
        }

        // Check to see if we are under a cooldown.
        // We apply the cooldown to the press action for press-only and press/release.
        // We apply the cooldown to the release action for release-only.
        if pressed == bind.has_press() {
            if let Some(cooldown) = bind.cooldown {
                match self.niri.bind_cooldown_timers.entry(bind.key) {
                    // The bind is on cooldown, so don't run its action.
                    Entry::Occupied(_) => return,
                    Entry::Vacant(entry) => {
                        let timer = Timer::from_duration(cooldown);
                        let token = self
                            .niri
                            .event_loop
                            .insert_source(timer, move |_, _, state| {
                                if state.niri.bind_cooldown_timers.remove(&bind.key).is_none() {
                                    error!("bind cooldown timer entry disappeared");
                                }
                                TimeoutAction::Drop
                            })
                            .unwrap();
                        entry.insert(token);
                    }
                }
            }
        }

        let bind_key = bind.key;
        let Some(action) = bind.into_action(pressed) else {
            return;
        };

        self.do_action_with_owner(action, allowed_when_locked, time, Some(bind_key));
    }

    /// Immediately cancels zoom/screenshot holds and releases all pending binds.
    ///
    /// Used on lost-release boundaries (VT switch, suspend, winit focus loss,
    /// external session pause) where no frames may remain for an animated restore.
    pub(crate) fn cancel_holds_and_release_inputs(&mut self, time: InputTime) {
        self.cancel_zoom_hold_immediate();
        self.cancel_screenshot_axes_holds();
        if self.niri.screenshot_ui.clear_move_hold() {
            self.niri.queue_redraw_all();
        }
        self.end_zoom_lock_hold();
        self.commit_zoom_pinch();
        self.release_held_inputs(time);
    }

    /// Forgets all held inputs, running the release actions of anything that was still held.
    pub fn release_held_inputs(&mut self, time: InputTime) {
        let mut binds = Vec::new();
        binds.extend(
            self.niri
                .pending_release_binds
                .drain()
                .map(|(_, bind)| bind),
        );
        binds.extend(
            self.niri
                .pending_mouse_release_binds
                .drain()
                .map(|(_, bind)| bind),
        );
        binds.extend(
            self.niri
                .pending_tablet_release_binds
                .drain()
                .map(|(_, bind)| bind),
        );

        // Forget the rest of the input state: the releases will never arrive.
        self.niri.clear_input_state();

        for bind in binds {
            self.handle_bind(bind, false, time);
        }
    }

    pub fn do_action(&mut self, action: Action, allow_when_locked: bool, time: InputTime) {
        self.do_action_with_owner(action, allow_when_locked, time, None);
    }

    fn do_action_with_owner(
        &mut self,
        action: Action,
        allow_when_locked: bool,
        time: InputTime,
        owner: Option<Key>,
    ) {
        if self.niri.is_locked() && !(allow_when_locked || allowed_when_locked(&action)) {
            return;
        }

        // Keep closed screenshot-editor actions (e.g. via IPC) from cancelling touch grabs.
        if is_screenshot_editor_action(&action) && !self.niri.screenshot_ui.is_open() {
            return;
        }

        if let Some(touch) = self.niri.seat.get_touch() {
            touch.cancel(self);
        }

        match action {
            Action::Quit(skip_confirmation) => {
                if !skip_confirmation && self.niri.exit_confirm_dialog.show() {
                    self.niri.queue_redraw_all();
                    return;
                }

                info!("quitting as requested");
                self.niri.stop_signal.stop()
            }
            Action::ChangeVt(vt) => {
                // Restore zoom immediately before switching VT (no frames may remain
                // for an animation to complete on), then release remaining held binds.
                self.cancel_holds_and_release_inputs(time);

                self.backend.change_vt(vt as i32);
            }
            Action::Suspend => {
                // Suspend may not deliver the key releases, so restore zoom immediately
                // and treat remaining held binds as released before suspending.
                self.cancel_holds_and_release_inputs(time);

                self.backend.suspend();
            }
            Action::PowerKeySuspend => {
                // Don't let the key press that woke the system up put it right back to sleep.
                if self.niri.should_ignore_power_key() {
                    return;
                }

                self.do_action(Action::Suspend, allow_when_locked, time);
            }
            Action::PowerOffMonitors => {
                self.niri.deactivate_monitors(&mut self.backend);
            }
            Action::PowerOnMonitors => {
                self.niri.activate_monitors(&mut self.backend);
            }
            Action::ToggleDebugTint => {
                self.backend.toggle_debug_tint();
                self.niri.queue_redraw_all();
            }
            Action::DebugToggleOpaqueRegions => {
                self.niri.debug_draw_opaque_regions = !self.niri.debug_draw_opaque_regions;
                self.niri.queue_redraw_all();
            }
            Action::DebugToggleDamage => {
                self.niri.debug_toggle_damage();
            }
            Action::ToggleTouchpad => {
                self.niri.touchpad_disabled_by_toggle = !self.niri.touchpad_disabled_by_toggle;
                let config = self.niri.config.borrow();
                for mut device in self.niri.devices.iter().cloned() {
                    if device.config_tap_finger_count() > 0 {
                        apply_libinput_settings(
                            &config.input,
                            &mut device,
                            self.niri.touchpad_disabled_by_toggle,
                        );
                    }
                }
            }
            Action::Spawn(command) => {
                let (token, _) = self.niri.activation_state.create_external_token(None);
                self.spawner.spawn(command, Some(token.clone()));
            }
            Action::SpawnSh(command) => {
                let (token, _) = self.niri.activation_state.create_external_token(None);
                self.spawner.spawn_sh(command, Some(token.clone()));
            }
            Action::DoScreenTransition(delay_ms) => {
                self.backend.with_primary_renderer(|renderer| {
                    self.niri.do_screen_transition(renderer, delay_ms);
                });
            }
            Action::ScreenshotScreen(write_to_disk, show_pointer, send_notification, path) => {
                let active = self.niri.layout.active_output().cloned();
                if let Some(active) = active {
                    self.backend.with_primary_renderer(|renderer| {
                        if let Err(err) = self.niri.screenshot(
                            renderer,
                            &active,
                            write_to_disk,
                            show_pointer,
                            send_notification,
                            path,
                        ) {
                            warn!("error taking screenshot: {err:?}");
                        }
                    });
                }
            }
            Action::ConfirmScreenshot {
                write_to_disk,
                format,
                quality,
            } => {
                self.confirm_screenshot(if write_to_disk {
                    ExportRequest::Save {
                        path: None,
                        format,
                        quality,
                    }
                } else {
                    ExportRequest::ClipboardOnly
                });
            }
            Action::CancelScreenshot => {
                self.close_screenshot_ui();
            }
            Action::ScreenshotMoveSelectionHold => {
                if let Some(key) = owner {
                    self.niri.screenshot_ui.begin_move_hold(key);
                    self.niri.queue_redraw_all();
                } else {
                    warn!("ignoring screenshot-move-selection-hold without a bind owner");
                }
            }
            Action::ScreenshotMoveSelectionHoldRelease => {
                match owner {
                    Some(key) => self.niri.screenshot_ui.end_move_hold(key),
                    None => {
                        self.niri.screenshot_ui.clear_move_hold();
                    }
                }
                self.niri.queue_redraw_all();
            }
            Action::ScreenshotAxesHold => {
                if let Some(key) = owner {
                    self.niri.screenshot_ui.begin_axes_hold(key);
                    self.niri.queue_redraw_all();
                } else {
                    warn!("ignoring screenshot-axes-hold without a bind owner");
                }
            }
            Action::ScreenshotAxesHoldRelease => {
                match owner {
                    Some(key) => self.niri.screenshot_ui.end_axes_hold(key),
                    None => {
                        self.niri.screenshot_ui.clear_axes_holds();
                    }
                }
                self.niri.queue_redraw_all();
            }
            Action::Screenshot {
                tool,
                show_pointer,
                send_notification,
                path,
            } => {
                self.open_screenshot_ui(show_pointer, send_notification, path, tool);
                self.niri.cancel_mru();
            }
            Action::ScreenshotWindow(write_to_disk, show_pointer, send_notification, path) => {
                let focus = self.niri.layout.focus_with_output();
                if let Some((mapped, output)) = focus {
                    self.backend.with_primary_renderer(|renderer| {
                        if let Err(err) = self.niri.screenshot_window(
                            renderer,
                            output,
                            mapped,
                            write_to_disk,
                            show_pointer,
                            send_notification,
                            path,
                        ) {
                            warn!("error taking screenshot: {err:?}");
                        }
                    });
                }
            }
            Action::ScreenshotWindowById {
                id,
                write_to_disk,
                show_pointer,
                send_notification,
                path,
            } => {
                let id = MappedId::specific(id);
                if let Some((mapped, Some(output))) = self.niri.find_mapped_output_by_id(id) {
                    self.backend.with_primary_renderer(|renderer| {
                        if let Err(err) = self.niri.screenshot_window(
                            renderer,
                            output,
                            mapped,
                            write_to_disk,
                            show_pointer,
                            send_notification,
                            path,
                        ) {
                            warn!("error taking screenshot: {err:?}");
                        }
                    });
                }
            }
            Action::ToggleKeyboardShortcutsInhibit => {
                if let Some(inhibitor) = self.niri.keyboard_focus.surface().and_then(|surface| {
                    self.niri
                        .keyboard_shortcuts_inhibiting_surfaces
                        .get(surface)
                }) {
                    if inhibitor.is_active() {
                        inhibitor.inactivate();
                    } else {
                        inhibitor.activate();
                    }
                }
            }
            Action::CloseWindow => {
                if let Some(mapped) = self.niri.layout.focus() {
                    mapped.toplevel().send_close();
                }
            }
            Action::CloseWindowById(id) => {
                let id = MappedId::specific(id);
                if let Some((mapped, _)) = self.niri.find_mapped_output_by_id(id) {
                    mapped.toplevel().send_close();
                }
            }
            Action::FullscreenWindow => {
                let focus = self.niri.layout.focus().map(|m| m.window.clone());
                if let Some(window) = focus {
                    self.niri.layout.toggle_fullscreen(&window);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FullscreenWindowById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.toggle_fullscreen(&window);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::ToggleWindowedFullscreen => {
                let focus = self.niri.layout.focus().map(|m| m.window.clone());
                if let Some(window) = focus {
                    self.niri.layout.toggle_windowed_fullscreen(&window);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::ToggleWindowedFullscreenById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.toggle_windowed_fullscreen(&window);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowFullscreen => {
                let focus = self.niri.layout.focus().map(|m| m.window.clone());
                if let Some(window) = focus {
                    self.niri.layout.set_fullscreen(&window, true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowFullscreenById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.set_fullscreen(&window, true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::UnsetWindowFullscreen => {
                let focus = self.niri.layout.focus().map(|m| m.window.clone());
                if let Some(window) = focus {
                    self.niri.layout.set_fullscreen(&window, false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::UnsetWindowFullscreenById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.set_fullscreen(&window, false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowedFullscreen => {
                let focus = self.niri.layout.focus().map(|m| m.window.clone());
                if let Some(window) = focus {
                    self.niri.layout.set_windowed_fullscreen(&window, true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowedFullscreenById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.set_windowed_fullscreen(&window, true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::UnsetWindowedFullscreen => {
                let focus = self.niri.layout.focus().map(|m| m.window.clone());
                if let Some(window) = focus {
                    self.niri.layout.set_windowed_fullscreen(&window, false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::UnsetWindowedFullscreenById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.set_windowed_fullscreen(&window, false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowMaximizedToEdges => {
                let focus = self.niri.layout.focus().map(|m| m.window.clone());
                if let Some(window) = focus {
                    self.niri.layout.set_maximized(&window, true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowMaximizedToEdgesById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.set_maximized(&window, true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::UnsetWindowMaximizedToEdges => {
                let focus = self.niri.layout.focus().map(|m| m.window.clone());
                if let Some(window) = focus {
                    self.niri.layout.set_maximized(&window, false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::UnsetWindowMaximizedToEdgesById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.set_maximized(&window, false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusWindow(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.focus_window(&window);
                }
            }
            Action::FocusWindowInColumn(index) => {
                self.niri.layout.focus_window_in_column(index);
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowPrevious(scope, filter) => {
                let layout = &self.niri.layout;
                let current = layout.focus();
                let app_id =
                    |win: &Mapped| with_toplevel_role(win.toplevel(), |role| role.app_id.clone());

                let current_app_id = current
                    .filter(|_| filter == MruFilter::AppId)
                    .and_then(app_id);

                if let Some(window) = layout
                    .windows()
                    .filter(|(_, win)| Some(win.id()) != current.map(|win| win.id()))
                    .filter(|(mon, win)| match scope {
                        MruScope::All => true,
                        MruScope::Output => mon.map(|mon| mon.output()) == layout.active_output(),
                        MruScope::Workspace => layout
                            .active_workspace()
                            .is_some_and(|ws| ws.has_window(&win.window)),
                    })
                    .filter(|(_, win)| {
                        current_app_id
                            .as_ref()
                            .is_none_or(|current| app_id(win).as_ref() == Some(current))
                    })
                    .max_by_key(|(_, win)| win.get_focus_timestamp())
                    .map(|(_, win)| win.window.clone())
                {
                    // Commit current focus so repeated focus-window-previous works as expected.
                    self.niri.mru_apply_keyboard_commit();

                    self.focus_window(&window);
                }
            }
            Action::FocusPanelNext => {
                self.niri.focus_panel(true);
            }
            Action::FocusPanelPrevious => {
                self.niri.focus_panel(false);
            }
            Action::SwitchLayout(action) => {
                let keyboard = &self.niri.seat.get_keyboard().unwrap();
                keyboard.with_xkb_state(self, |mut state| match action {
                    LayoutSwitchTarget::Next => state.cycle_next_layout(),
                    LayoutSwitchTarget::Prev => state.cycle_prev_layout(),
                    LayoutSwitchTarget::Index(layout) => {
                        let num_layouts = state.xkb().lock().unwrap().layouts().count();
                        if usize::from(layout) >= num_layouts {
                            warn!("requested layout doesn't exist")
                        } else {
                            state.set_layout(Layout(layout.into()))
                        }
                    }
                });
            }
            Action::MoveColumnLeft(focus) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_left();
                } else {
                    self.niri.layout.move_left(focus);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnRight(focus) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_right();
                } else {
                    self.niri.layout.move_right(focus);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnToFirst(focus) => {
                self.niri.layout.move_column_to_first(focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnToLast(focus) => {
                self.niri.layout.move_column_to_last(focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnLeftOrToMonitorLeft => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_left();
                } else if let Some(output) = self.niri.output_left() {
                    if self.niri.layout.move_column_left_or_to_output(&output)
                        && !self.maybe_warp_cursor_to_focus_centered()
                    {
                        self.move_cursor_to_output(&output);
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.move_left(true);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnRightOrToMonitorRight => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_right();
                } else if let Some(output) = self.niri.output_right() {
                    if self.niri.layout.move_column_right_or_to_output(&output)
                        && !self.maybe_warp_cursor_to_focus_centered()
                    {
                        self.move_cursor_to_output(&output);
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.move_right(true);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowDown(focus) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_down();
                } else {
                    self.niri.layout.move_down(focus);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowUp(focus) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_up();
                } else {
                    self.niri.layout.move_up(focus);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowDownOrToWorkspaceDown => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_down();
                } else {
                    self.niri.layout.move_down_or_to_workspace_down();
                    self.maybe_warp_cursor_to_focus();
                }
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowUpOrToWorkspaceUp => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_up();
                } else {
                    self.niri.layout.move_up_or_to_workspace_up();
                    self.maybe_warp_cursor_to_focus();
                }
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ConsumeOrExpelWindowLeft => {
                self.niri.layout.consume_or_expel_window_left(None);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ConsumeOrExpelWindowLeftById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.consume_or_expel_window_left(Some(&window));
                    self.maybe_warp_cursor_to_focus();
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::ConsumeOrExpelWindowRight => {
                self.niri.layout.consume_or_expel_window_right(None);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ConsumeOrExpelWindowRightById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri
                        .layout
                        .consume_or_expel_window_right(Some(&window));
                    self.maybe_warp_cursor_to_focus();
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusColumnLeft => {
                self.niri.layout.focus_left();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnLeftUnderMouse => {
                if let Some((output, ws)) = self.niri.workspace_under_cursor(true) {
                    let ws_id = ws.id();
                    let ws = {
                        let mut workspaces = self.niri.layout.workspaces_mut();
                        workspaces.find(|ws| ws.id() == ws_id).unwrap()
                    };
                    ws.focus_left();
                    self.maybe_warp_cursor_to_focus();
                    self.niri.layer_shell_on_demand_focus = None;
                    self.niri.queue_redraw(&output);
                }
            }
            Action::FocusColumnRight => {
                self.niri.layout.focus_right();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnRightUnderMouse => {
                if let Some((output, ws)) = self.niri.workspace_under_cursor(true) {
                    let ws_id = ws.id();
                    let ws = {
                        let mut workspaces = self.niri.layout.workspaces_mut();
                        workspaces.find(|ws| ws.id() == ws_id).unwrap()
                    };
                    ws.focus_right();
                    self.maybe_warp_cursor_to_focus();
                    self.niri.layer_shell_on_demand_focus = None;
                    self.niri.queue_redraw(&output);
                }
            }
            Action::FocusColumnFirst => {
                self.niri.layout.focus_column_first();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnLast => {
                self.niri.layout.focus_column_last();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnRightOrFirst => {
                self.niri.layout.focus_column_right_or_first();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnLeftOrLast => {
                self.niri.layout.focus_column_left_or_last();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumn(index) => {
                self.niri.layout.focus_column(index);
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowOrMonitorUp => {
                if let Some(output) = self.niri.output_up() {
                    if self.niri.layout.focus_window_up_or_output(&output)
                        && !self.maybe_warp_cursor_to_focus_centered()
                    {
                        self.move_cursor_to_output(&output);
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.focus_up();
                    self.maybe_warp_cursor_to_focus();
                }
                self.niri.layer_shell_on_demand_focus = None;

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowOrMonitorDown => {
                if let Some(output) = self.niri.output_down() {
                    if self.niri.layout.focus_window_down_or_output(&output)
                        && !self.maybe_warp_cursor_to_focus_centered()
                    {
                        self.move_cursor_to_output(&output);
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.focus_down();
                    self.maybe_warp_cursor_to_focus();
                }
                self.niri.layer_shell_on_demand_focus = None;

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnOrMonitorLeft => {
                if let Some(output) = self.niri.output_left() {
                    if self.niri.layout.focus_column_left_or_output(&output)
                        && !self.maybe_warp_cursor_to_focus_centered()
                    {
                        self.move_cursor_to_output(&output);
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.focus_left();
                    self.maybe_warp_cursor_to_focus();
                }
                self.niri.layer_shell_on_demand_focus = None;

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnOrMonitorRight => {
                if let Some(output) = self.niri.output_right() {
                    if self.niri.layout.focus_column_right_or_output(&output)
                        && !self.maybe_warp_cursor_to_focus_centered()
                    {
                        self.move_cursor_to_output(&output);
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.focus_right();
                    self.maybe_warp_cursor_to_focus();
                }
                self.niri.layer_shell_on_demand_focus = None;

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowDown => {
                self.niri.layout.focus_down();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowUp => {
                self.niri.layout.focus_up();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowDownOrColumnLeft => {
                self.niri.layout.focus_down_or_left();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowDownOrColumnRight => {
                self.niri.layout.focus_down_or_right();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowUpOrColumnLeft => {
                self.niri.layout.focus_up_or_left();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowUpOrColumnRight => {
                self.niri.layout.focus_up_or_right();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowOrWorkspaceDown => {
                self.niri.layout.focus_window_or_workspace_down();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowOrWorkspaceUp => {
                self.niri.layout.focus_window_or_workspace_up();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowTop => {
                self.niri.layout.focus_window_top();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowBottom => {
                self.niri.layout.focus_window_bottom();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowDownOrTop => {
                self.niri.layout.focus_window_down_or_top();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowUpOrBottom => {
                self.niri.layout.focus_window_up_or_bottom();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowToWorkspaceDown(focus) => {
                self.niri.layout.move_to_workspace_down(focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowToWorkspaceUp(focus) => {
                self.niri.layout.move_to_workspace_up(focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowToWorkspace(reference, focus) => {
                let Some((output, index)) = self.niri.resolve_workspace_reference(reference) else {
                    return;
                };

                let activate = if focus {
                    ActivateWindow::Smart
                } else {
                    ActivateWindow::No
                };

                if let Some(output) = output {
                    self.niri
                        .layout
                        .move_to_output(None, &output, Some(index), activate);

                    if focus {
                        if !self.maybe_warp_cursor_to_focus_centered() {
                            self.move_cursor_to_output(&output);
                        }
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.move_to_workspace(None, index, activate);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowToWorkspaceById {
                window_id: id,
                reference,
                focus,
            } => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    if let Some((output, index)) =
                        self.niri.find_output_and_workspace_index(reference)
                    {
                        let target_was_active = self
                            .niri
                            .layout
                            .active_output()
                            .is_some_and(|active| output.as_ref() == Some(active));

                        let activate = if focus {
                            ActivateWindow::Smart
                        } else {
                            ActivateWindow::No
                        };

                        if let Some(output) = output {
                            self.niri.layout.move_to_output(
                                Some(&window),
                                &output,
                                Some(index),
                                activate,
                            );

                            // If the active output changed (window was moved and focused).
                            #[allow(clippy::collapsible_if)]
                            if !target_was_active
                                && self.niri.layout.active_output() == Some(&output)
                            {
                                if !self.maybe_warp_cursor_to_focus_centered() {
                                    self.move_cursor_to_output(&output);
                                }
                            }
                        } else {
                            self.niri
                                .layout
                                .move_to_workspace(Some(&window), index, activate);

                            // If we focused the target window.
                            let new_focus = self.niri.layout.focus();
                            if new_focus.is_some_and(|win| win.window == window) {
                                self.maybe_warp_cursor_to_focus();
                            }
                        }

                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                }
            }
            Action::MoveWindowToNewWorkspaceBelow(reference, focus) => {
                self.move_window_to_new_workspace(reference, true, focus);
            }
            Action::MoveWindowToNewWorkspaceAbove(reference, focus) => {
                self.move_window_to_new_workspace(reference, false, focus);
            }
            Action::MoveColumnToNewWorkspaceBelow(reference, focus) => {
                self.move_column_to_new_workspace(reference, true, focus);
            }
            Action::MoveColumnToNewWorkspaceAbove(reference, focus) => {
                self.move_column_to_new_workspace(reference, false, focus);
            }
            Action::MoveColumnToWorkspaceDown(focus) => {
                self.niri.layout.move_column_to_workspace_down(focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnToWorkspaceUp(focus) => {
                self.niri.layout.move_column_to_workspace_up(focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnToWorkspace(reference, focus) => {
                let Some((output, index)) = self.niri.resolve_workspace_reference(reference) else {
                    return;
                };

                if let Some(output) = output {
                    self.niri
                        .layout
                        .move_column_to_output(&output, Some(index), focus);
                    if focus && !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                } else {
                    self.niri.layout.move_column_to_workspace(index, focus);
                    if focus {
                        self.maybe_warp_cursor_to_focus();
                    }
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnToIndex(idx, focus) => {
                self.niri.layout.move_column_to_index(idx, focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWorkspaceDown(skip_animation) => {
                self.niri.layout.switch_workspace_down(!skip_animation);
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWorkspaceDownUnderMouse => {
                if let Some(output) = self.niri.output_under_cursor() {
                    if let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) {
                        mon.switch_workspace_down(true);
                        self.maybe_warp_cursor_to_focus();
                        self.niri.layer_shell_on_demand_focus = None;
                        self.niri.queue_redraw(&output);
                    }
                }
            }
            Action::FocusWorkspaceUp(skip_animation) => {
                self.niri.layout.switch_workspace_up(!skip_animation);
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWorkspaceUpUnderMouse => {
                if let Some(output) = self.niri.output_under_cursor() {
                    if let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) {
                        mon.switch_workspace_up(true);
                        self.maybe_warp_cursor_to_focus();
                        self.niri.layer_shell_on_demand_focus = None;
                        self.niri.queue_redraw(&output);
                    }
                }
            }
            Action::FocusWorkspace(reference, skip_animation) => {
                let animate = !skip_animation;
                let Some((output, index)) = self.niri.resolve_workspace_reference(reference) else {
                    return;
                };

                if let Some(output) = output {
                    self.niri.layout.focus_output(&output);
                    self.niri.layout.switch_workspace(index, animate);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                } else {
                    let config = &self.niri.config;
                    if config.borrow().input.workspace_auto_back_and_forth {
                        self.niri
                            .layout
                            .switch_workspace_auto_back_and_forth(index, animate);
                    } else {
                        self.niri.layout.switch_workspace(index, animate);
                    }
                    self.maybe_warp_cursor_to_focus();
                }
                self.niri.layer_shell_on_demand_focus = None;

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWorkspacePrevious(skip_animation) => {
                self.niri.layout.switch_workspace_previous(!skip_animation);
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWorkspaceDown => {
                self.niri.layout.move_workspace_down();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWorkspaceUp => {
                self.niri.layout.move_workspace_up();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWorkspaceToIndex(new_idx) => {
                let new_idx = new_idx.saturating_sub(1);
                self.niri.layout.move_workspace_to_idx(None, new_idx);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWorkspaceToIndexByRef { new_idx, reference } => {
                if let Some(res) = self.niri.find_output_and_workspace_index(reference) {
                    let new_idx = new_idx.saturating_sub(1);
                    self.niri.layout.move_workspace_to_idx(Some(res), new_idx);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWorkspaceName(name) => {
                self.niri.layout.set_workspace_name(name, None);
            }
            Action::SetWorkspaceNameByRef { name, reference } => {
                self.niri.layout.set_workspace_name(name, Some(reference));
            }
            Action::UnsetWorkspaceName => {
                self.niri.layout.unset_workspace_name(None);
            }
            Action::UnsetWorkSpaceNameByRef(reference) => {
                self.niri.layout.unset_workspace_name(Some(reference));
            }
            Action::ConsumeWindowIntoColumn => {
                self.niri.layout.consume_into_column();
                // This does not cause immediate focus or window size change, so warping mouse to
                // focus won't do anything here.
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ExpelWindowFromColumn => {
                self.niri.layout.expel_from_column();
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::SwapWindowRight(focus) => {
                self.niri
                    .layout
                    .swap_window_in_direction(ScrollDirection::Right, focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::SwapWindowLeft(focus) => {
                self.niri
                    .layout
                    .swap_window_in_direction(ScrollDirection::Left, focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ToggleColumnTabbedDisplay => {
                self.niri.layout.toggle_column_tabbed_display();
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::SetColumnDisplay(display) => {
                self.niri.layout.set_column_display(display);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::SwitchPresetColumnWidth => {
                self.niri.layout.toggle_width(true);
            }
            Action::SwitchPresetColumnWidthBack => {
                self.niri.layout.toggle_width(false);
            }
            Action::SwitchPresetWindowWidth => {
                self.niri.layout.toggle_window_width(None, true);
            }
            Action::SwitchPresetWindowWidthBack => {
                self.niri.layout.toggle_window_width(None, false);
            }
            Action::SwitchPresetWindowWidthById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.toggle_window_width(Some(&window), true);
                }
            }
            Action::SwitchPresetWindowWidthBackById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.toggle_window_width(Some(&window), false);
                }
            }
            Action::SwitchPresetWindowHeight => {
                self.niri.layout.toggle_window_height(None, true);
            }
            Action::SwitchPresetWindowHeightBack => {
                self.niri.layout.toggle_window_height(None, false);
            }
            Action::SwitchPresetWindowHeightById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.toggle_window_height(Some(&window), true);
                }
            }
            Action::SwitchPresetWindowHeightBackById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.toggle_window_height(Some(&window), false);
                }
            }
            Action::CenterColumn => {
                self.niri.layout.center_column();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::CenterWindow => {
                self.niri.layout.center_window(None);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::CenterWindowById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.center_window(Some(&window));
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::CenterVisibleColumns => {
                self.niri.layout.center_visible_columns();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MaximizeColumn => {
                self.niri.layout.toggle_full_width();
            }
            Action::MaximizeWindowToEdges => {
                let focus = self.niri.layout.focus().map(|m| m.window.clone());
                if let Some(window) = focus {
                    self.niri.layout.toggle_maximized(&window);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MaximizeWindowToEdgesById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.toggle_maximized(&window);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitorLeft => {
                if let Some(output) = self.niri.output_left() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitorRight => {
                if let Some(output) = self.niri.output_right() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitorDown => {
                if let Some(output) = self.niri.output_down() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitorUp => {
                if let Some(output) = self.niri.output_up() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitorPrevious => {
                if let Some(output) = self.niri.output_previous() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitorNext => {
                if let Some(output) = self.niri.output_next() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitor(output) => {
                if let Some(output) = self.niri.output_by_name_match(&output).cloned() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorLeft => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_left_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_left() {
                    self.niri
                        .layout
                        .move_to_output(None, &output, None, ActivateWindow::Smart);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorRight => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_right_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_right() {
                    self.niri
                        .layout
                        .move_to_output(None, &output, None, ActivateWindow::Smart);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorDown => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_down_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_down() {
                    self.niri
                        .layout
                        .move_to_output(None, &output, None, ActivateWindow::Smart);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorUp => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_up_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_up() {
                    self.niri
                        .layout
                        .move_to_output(None, &output, None, ActivateWindow::Smart);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorPrevious => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_previous_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_previous() {
                    self.niri
                        .layout
                        .move_to_output(None, &output, None, ActivateWindow::Smart);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorNext => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_next_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_next() {
                    self.niri
                        .layout
                        .move_to_output(None, &output, None, ActivateWindow::Smart);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitor(output) => {
                if let Some(output) = self.niri.output_by_name_match(&output).cloned() {
                    if self.niri.screenshot_ui.is_open() {
                        self.move_cursor_to_output(&output);
                        self.niri.screenshot_ui.move_to_output(output);
                    } else {
                        self.niri
                            .layout
                            .move_to_output(None, &output, None, ActivateWindow::Smart);
                        self.niri.layout.focus_output(&output);
                        if !self.maybe_warp_cursor_to_focus_centered() {
                            self.move_cursor_to_output(&output);
                        }
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorById { id, output } => {
                if let Some(output) = self.niri.output_by_name_match(&output).cloned() {
                    let id = MappedId::specific(id);
                    if let Some(window) = self.niri.find_window_by_id(id) {
                        let target_was_active = self
                            .niri
                            .layout
                            .active_output()
                            .is_some_and(|active| output == *active);

                        self.niri.layout.move_to_output(
                            Some(&window),
                            &output,
                            None,
                            ActivateWindow::Smart,
                        );

                        // If the active output changed (window was moved and focused).
                        #[allow(clippy::collapsible_if)]
                        if !target_was_active && self.niri.layout.active_output() == Some(&output) {
                            if !self.maybe_warp_cursor_to_focus_centered() {
                                self.move_cursor_to_output(&output);
                            }
                        }

                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                }
            }
            Action::MoveColumnToMonitorLeft => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_left_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_left() {
                    self.niri.layout.move_column_to_output(&output, None, true);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveColumnToMonitorRight => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_right_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_right() {
                    self.niri.layout.move_column_to_output(&output, None, true);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveColumnToMonitorDown => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_down_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_down() {
                    self.niri.layout.move_column_to_output(&output, None, true);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveColumnToMonitorUp => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_up_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_up() {
                    self.niri.layout.move_column_to_output(&output, None, true);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveColumnToMonitorPrevious => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_previous_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_previous() {
                    self.niri.layout.move_column_to_output(&output, None, true);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveColumnToMonitorNext => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_next_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_next() {
                    self.niri.layout.move_column_to_output(&output, None, true);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveColumnToMonitor(output) => {
                if let Some(output) = self.niri.output_by_name_match(&output).cloned() {
                    if self.niri.screenshot_ui.is_open() {
                        self.move_cursor_to_output(&output);
                        self.niri.screenshot_ui.move_to_output(output);
                    } else {
                        self.niri.layout.move_column_to_output(&output, None, true);
                        self.niri.layout.focus_output(&output);
                        if !self.maybe_warp_cursor_to_focus_centered() {
                            self.move_cursor_to_output(&output);
                        }
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetColumnWidth(change) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.set_width(change);

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                } else {
                    self.niri.layout.set_column_width(change);
                }
            }
            Action::SetWindowWidth(change) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.set_width(change);

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                } else {
                    self.niri.layout.set_window_width(None, change);
                }
            }
            Action::SetWindowWidthById { id, change } => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.set_window_width(Some(&window), change);
                }
            }
            Action::SetWindowHeight(change) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.set_height(change);

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                } else {
                    self.niri.layout.set_window_height(None, change);
                }
            }
            Action::SetWindowHeightById { id, change } => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.set_window_height(Some(&window), change);
                }
            }
            Action::ResetWindowHeight => {
                self.niri.layout.reset_window_height(None);
            }
            Action::ResetWindowHeightById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.reset_window_height(Some(&window));
                }
            }
            Action::ExpandColumnToAvailableWidth => {
                self.niri.layout.expand_column_to_available_width();
            }
            Action::ShowHotkeyOverlay => {
                if self.niri.hotkey_overlay.show() {
                    self.niri.queue_redraw_all();

                    #[cfg(feature = "dbus")]
                    self.niri.a11y_announce_hotkey_overlay();
                }
            }
            Action::MoveWorkspaceToMonitorLeft => {
                if let Some(output) = self.niri.output_left() {
                    self.niri.layout.move_workspace_to_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWorkspaceToMonitorRight => {
                if let Some(output) = self.niri.output_right() {
                    self.niri.layout.move_workspace_to_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWorkspaceToMonitorDown => {
                if let Some(output) = self.niri.output_down() {
                    self.niri.layout.move_workspace_to_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWorkspaceToMonitorUp => {
                if let Some(output) = self.niri.output_up() {
                    self.niri.layout.move_workspace_to_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWorkspaceToMonitorPrevious => {
                if let Some(output) = self.niri.output_previous() {
                    self.niri.layout.move_workspace_to_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWorkspaceToMonitorNext => {
                if let Some(output) = self.niri.output_next() {
                    self.niri.layout.move_workspace_to_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWorkspaceToMonitor(new_output) => {
                if let Some(new_output) = self.niri.output_by_name_match(&new_output).cloned() {
                    if self.niri.layout.move_workspace_to_output(&new_output) {
                        if !self.maybe_warp_cursor_to_focus_centered() {
                            self.move_cursor_to_output(&new_output);
                        }
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                }
            }
            Action::MoveWorkspaceToMonitorByRef {
                output_name,
                reference,
            } => {
                if let Some((output, old_idx)) =
                    self.niri.find_output_and_workspace_index(reference)
                {
                    if let Some(new_output) = self.niri.output_by_name_match(&output_name).cloned()
                    {
                        if self.niri.layout.move_workspace_to_output_by_id(
                            old_idx,
                            output,
                            &new_output,
                        ) {
                            if !self.maybe_warp_cursor_to_focus_centered() {
                                self.move_cursor_to_output(&new_output);
                            }
                            // FIXME: granular
                            self.niri.queue_redraw_all();
                        }
                    }
                }
            }
            Action::ToggleWindowFloating => {
                self.niri.layout.toggle_window_floating(None);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ToggleWindowFloatingById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.toggle_window_floating(Some(&window));
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToFloating => {
                self.niri.layout.set_window_floating(None, true);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowToFloatingById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.set_window_floating(Some(&window), true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToTiling => {
                self.niri.layout.set_window_floating(None, false);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowToTilingById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_window_by_id(id) {
                    self.niri.layout.set_window_floating(Some(&window), false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusFloating => {
                self.niri.layout.focus_floating();
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusTiling => {
                self.niri.layout.focus_tiling();
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::SwitchFocusBetweenFloatingAndTiling => {
                self.niri.layout.switch_focus_floating_tiling();
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveFloatingWindowById { id, x, y } => {
                let window = if let Some(id) = id {
                    let id = MappedId::specific(id);
                    let window = self.niri.find_window_by_id(id);
                    if window.is_none() {
                        return;
                    }
                    window
                } else {
                    None
                };

                self.niri
                    .layout
                    .move_floating_window(window.as_ref(), x, y, true);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ToggleWindowRuleOpacity => {
                let active_window = self
                    .niri
                    .layout
                    .active_workspace_mut()
                    .and_then(|ws| ws.active_window_mut());
                if let Some(window) = active_window {
                    if window.rules().opacity.is_some_and(|o| o != 1.) {
                        window.toggle_ignore_opacity_window_rule();
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                }
            }
            Action::ToggleWindowRuleOpacityById(id) => {
                let window = self
                    .niri
                    .layout
                    .workspaces_mut()
                    .find_map(|ws| ws.windows_mut().find(|w| w.id().get() == id));
                if let Some(window) = window {
                    if window.rules().opacity.is_some_and(|o| o != 1.) {
                        window.toggle_ignore_opacity_window_rule();
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                }
            }
            Action::SetDynamicCastWindow => {
                let id = self
                    .niri
                    .layout
                    .active_workspace()
                    .and_then(|ws| ws.active_window())
                    .map(|mapped| mapped.id().get());
                if let Some(id) = id {
                    self.set_dynamic_cast_target(CastTarget::Window { id });
                }
            }
            Action::SetDynamicCastWindowById(id) => {
                let layout = &self.niri.layout;
                if layout.windows().any(|(_, mapped)| mapped.id().get() == id) {
                    self.set_dynamic_cast_target(CastTarget::Window { id });
                }
            }
            Action::SetDynamicCastMonitor(output) => {
                let output = match output {
                    None => self.niri.layout.active_output(),
                    Some(name) => self.niri.output_by_name_match(&name),
                };
                if let Some(output) = output {
                    self.set_dynamic_cast_target(CastTarget::output(output));
                }
            }
            Action::ClearDynamicCastTarget => {
                self.set_dynamic_cast_target(CastTarget::Nothing);
            }
            Action::StopCast(session_id) => {
                self.niri.stop_cast(CastSessionId::from(session_id));
            }
            Action::ToggleOverview => {
                self.toggle_overview();
                self.niri.queue_redraw_all();
            }
            Action::OpenOverview => {
                if self.overview_entry(|state| state.niri.layout.open_overview()) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::CloseOverview => {
                if self.niri.layout.close_overview() {
                    self.niri.queue_redraw_all();
                }
            }
            Action::ToggleWindowUrgent(id) => {
                let window = self
                    .niri
                    .layout
                    .workspaces_mut()
                    .find_map(|ws| ws.windows_mut().find(|w| w.id().get() == id));
                if let Some(window) = window {
                    let urgent = window.is_urgent();
                    window.set_urgent(!urgent);
                }
                self.niri.queue_redraw_all();
            }
            Action::SetWindowUrgent(id) => {
                let window = self
                    .niri
                    .layout
                    .workspaces_mut()
                    .find_map(|ws| ws.windows_mut().find(|w| w.id().get() == id));
                if let Some(window) = window {
                    window.set_urgent(true);
                }
                self.niri.queue_redraw_all();
            }
            Action::UnsetWindowUrgent(id) => {
                let window = self
                    .niri
                    .layout
                    .workspaces_mut()
                    .find_map(|ws| ws.windows_mut().find(|w| w.id().get() == id));
                if let Some(window) = window {
                    window.set_urgent(false);
                }
                self.niri.queue_redraw_all();
            }
            Action::LoadConfigFile(path) => {
                if let Some(watcher) = &self.niri.config_file_watcher {
                    watcher.load_config(path);
                }
            }
            Action::MruConfirm => {
                self.confirm_mru();
            }
            Action::MruCancel => {
                self.niri.cancel_mru();
            }
            Action::MruAdvance {
                direction,
                scope,
                filter,
            } => {
                if self.niri.window_mru_ui.is_open() {
                    self.niri.window_mru_ui.advance(direction, filter);
                    self.niri.queue_redraw_mru_output();
                } else if self.niri.config.borrow().recent_windows.on {
                    self.niri.mru_apply_keyboard_commit();

                    let config = self.niri.config.borrow();
                    let scope = scope.unwrap_or(self.niri.window_mru_ui.scope());

                    let mut wmru = WindowMru::new(&self.niri);
                    if !wmru.is_empty() {
                        wmru.set_scope(scope);
                        if let Some(filter) = filter {
                            wmru.set_filter(filter);
                        }

                        if let Some(output) = self.niri.layout.active_output() {
                            self.niri.window_mru_ui.open(
                                self.niri.clock.clone(),
                                wmru,
                                output.clone(),
                            );

                            // Only select the *next* window if some window (which should be the
                            // first one) is already focused. If nothing is focused, keep the first
                            // window (which is logically the "previously selected" one).
                            let keep_first = direction == MruDirection::Forward
                                && self.niri.layout.focus().is_none();
                            if !keep_first {
                                self.niri.window_mru_ui.advance(direction, None);
                            }

                            drop(config);
                            self.niri.queue_redraw_all();
                        }
                    }
                }
            }
            Action::MruCloseCurrentWindow => {
                if self.niri.window_mru_ui.is_open() {
                    if let Some(id) = self.niri.window_mru_ui.current_window_id() {
                        if let Some(w) = self.niri.find_window_by_id(id) {
                            if let Some(tl) = w.toplevel() {
                                tl.send_close();
                            }
                        }
                    }
                }
            }
            Action::MruFirst => {
                if self.niri.window_mru_ui.is_open() {
                    self.niri.window_mru_ui.first();
                    self.niri.queue_redraw_mru_output();
                }
            }
            Action::MruLast => {
                if self.niri.window_mru_ui.is_open() {
                    self.niri.window_mru_ui.last();
                    self.niri.queue_redraw_mru_output();
                }
            }
            Action::MruSetScope(scope) => {
                if self.niri.window_mru_ui.is_open() {
                    self.niri.window_mru_ui.set_scope(scope);
                    self.niri.queue_redraw_mru_output();
                }
            }
            Action::MruCycleScope => {
                if self.niri.window_mru_ui.is_open() {
                    self.niri.window_mru_ui.cycle_scope();
                    self.niri.queue_redraw_mru_output();
                }
            }
            Action::ZoomIn => {
                let factor = self.niri.config.borrow().zoom.increment_factor;
                self.zoom_by(factor);
            }
            Action::ZoomOut => {
                let factor = self.niri.config.borrow().zoom.increment_factor;
                self.zoom_by(1. / factor);
            }
            Action::SetZoomLevel(level) => {
                let level = level.0;
                if !level.is_finite() || level < 1. {
                    warn!("ignoring set-zoom-level with invalid level: {level}");
                    return;
                }
                self.set_zoom_level(level);
            }
            Action::ResetZoom => {
                self.set_zoom_level(1.);
            }
            Action::ZoomLock => {
                if let Some((output, anchor)) = self.zoom_target() {
                    if let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) {
                        mon.zoom_mut().toggle_locked(anchor);
                        self.niri.queue_redraw(&output);
                    }
                }
            }
            Action::Zoom(preset, lock) => {
                let preset = preset.0;
                if !preset.is_finite() || preset <= 1. {
                    warn!("ignoring zoom with invalid level: {preset}");
                    return;
                }
                self.toggle_zoom(preset, lock);
            }
            Action::ZoomHold(preset, lock) => {
                let preset = preset.0;
                if !preset.is_finite() || preset <= 1. {
                    warn!("ignoring zoom-hold with invalid level: {preset}");
                    return;
                }
                self.begin_zoom_hold(owner, preset, lock);
            }
            Action::ZoomHoldRelease => match owner {
                Some(key) => self.end_zoom_hold_for_owner(key),
                None => self.end_zoom_hold_animated(),
            },
            Action::ZoomLockHold => {
                self.begin_zoom_lock_hold(owner);
            }
            Action::ZoomLockHoldRelease => match owner {
                Some(key) => self.end_zoom_lock_hold_for_owner(key),
                None => self.end_zoom_lock_hold(),
            },
            // Editor-local screenshot commands are executed by the editor itself, which enforces
            // the gesture policies; only export and final close come back as compositor actions.
            Action::ScreenshotTool { .. }
            | Action::ScreenshotTogglePalette
            | Action::ScreenshotSetPalette { .. }
            | Action::ScreenshotPaletteColor { .. }
            | Action::ScreenshotBrushColor { .. }
            | Action::ScreenshotContext { .. }
            | Action::ScreenshotArrowColor { .. }
            | Action::ScreenshotRectangleColor { .. }
            | Action::ScreenshotUndo
            | Action::ScreenshotRedo
            | Action::ScreenshotTogglePointer
            | Action::ScreenshotSetPointer { .. }
            | Action::ScreenshotToggleAxes
            | Action::ScreenshotSetAxes { .. }
            | Action::ScreenshotConfirm
            | Action::ScreenshotCancel
            | Action::ScreenshotMoveSelection { .. }
            | Action::ScreenshotResizeSelection { .. }
            | Action::ScreenshotMagnifierZoom { .. }
            | Action::ScreenshotFocusNext
            | Action::ScreenshotFocusPrevious => {
                if let Some(action) = self.niri.screenshot_ui.execute_action(&action) {
                    match action {
                        EditorCommand::Export(request) => self.confirm_screenshot(request),
                        EditorCommand::Close => self.close_screenshot_ui(),
                    }
                }
                self.niri.queue_redraw_all();
            }
            Action::GlobalShortcutActivateAction(action) => {
                #[cfg(not(feature = "dbus"))]
                let _ = action;
                #[cfg(feature = "dbus")]
                {
                    let Some(shell) = self.niri.gnome_shell.as_ref() else {
                        error!(
                            "attempted to activate global shortcut {action} \
                             but gnome_shell is missing"
                        );
                        return;
                    };
                    shell.activate_action(action, time, &mut self.niri.activation_state);
                }
            }
            Action::GlobalShortcutDeactivateAction(action) => {
                #[cfg(not(feature = "dbus"))]
                let _ = action;
                #[cfg(feature = "dbus")]
                {
                    let Some(shell) = self.niri.gnome_shell.as_ref() else {
                        error!(
                            "attempted to deactivate global shortcut {action} \
                             but gnome_shell is missing"
                        );
                        return;
                    };
                    shell.deactivate_action(action, time, &mut self.niri.activation_state);
                }
            }
            Action::XxHotkeyPress(id) => {
                let serial = SERIAL_COUNTER.next_serial();
                let hotkeys = &mut self.niri.xx_hotkey_state;
                hotkeys.press(id, serial, time.millis());
            }
            Action::XxHotkeyRelease(id) => {
                let serial = SERIAL_COUNTER.next_serial();
                let hotkeys = &mut self.niri.xx_hotkey_state;
                hotkeys.release(id, serial, time.millis());
            }
            Action::ForceSendFrameCallbacks => {
                self.niri.force_send_frame_callbacks();
            }
            Action::TestAction => {
                #[cfg(test)]
                {
                    self.niri.test_action_count += 1;
                }
            }
        }
    }

    fn move_window_to_new_workspace(
        &mut self,
        reference: Option<WorkspaceReference>,
        below: bool,
        focus: bool,
    ) {
        let reference = match reference.map(|r| self.niri.resolve_workspace_reference(r)) {
            None => None,         // Use focused workspace.
            Some(None) => return, // Workspace wasn't found.
            Some(Some(r)) => Some(r),
        };
        let target_output = reference.as_ref().and_then(|(output, _)| output.clone());

        self.niri
            .layout
            .move_to_new_workspace(reference, below, focus);

        match target_output {
            Some(output) if focus => {
                if !self.maybe_warp_cursor_to_focus_centered() {
                    self.move_cursor_to_output(&output);
                }
            }
            _ => {
                self.maybe_warp_cursor_to_focus();
            }
        }

        // FIXME: granular
        self.niri.queue_redraw_all();
    }

    fn move_column_to_new_workspace(
        &mut self,
        reference: Option<WorkspaceReference>,
        below: bool,
        focus: bool,
    ) {
        let reference = match reference.map(|r| self.niri.resolve_workspace_reference(r)) {
            None => None,         // Use focused workspace.
            Some(None) => return, // Workspace wasn't found.
            Some(Some(r)) => Some(r),
        };
        let target_output = reference.as_ref().and_then(|(output, _)| output.clone());

        self.niri
            .layout
            .move_column_to_new_workspace(reference, below, focus);

        if focus {
            if let Some(output) = target_output {
                if !self.maybe_warp_cursor_to_focus_centered() {
                    self.move_cursor_to_output(&output);
                }
            } else {
                self.maybe_warp_cursor_to_focus();
            }
        }

        // FIXME: granular
        self.niri.queue_redraw_all();
    }

    pub fn maybe_clamp_to_window_grabbing_mouse(
        &self,
        pos: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        if !self.niri.keyboard_focus.is_layout() {
            return pos;
        }

        // Interactive move while it's starting, interactive resize, popups...
        // We do want to clamp while in ClickGrab though.
        let pointer = self.niri.seat.get_pointer().unwrap();
        let is_grabbed = pointer.with_grab(|_, grab| !grab.is::<ClickGrab<_>>());
        if is_grabbed.unwrap_or(false) {
            return pos;
        }

        let Some((win, output)) = self.niri.layout.focus_with_output() else {
            return pos;
        };
        if win.rules().grab_mouse_when_focused != Some(true) {
            return pos;
        }
        if self.niri.layout.interactive_move_is_moving() {
            // The focused window is being interactively moved.
            return pos;
        }
        let Some(monitor) = self.niri.layout.monitor_for_output(output) else {
            return pos;
        };

        // This uses the final position during animations which is probably the less weird option.
        // It matches warp-mouse-to-focus and tablet map-to-focused-window.
        let Some(rect) = monitor.active_window_visual_rectangle() else {
            return pos;
        };

        // We can't clamp to full size because the check for whether a rectangle contains a point is
        // non-inclusive (i.e. point exactly at the rightmost/bottommost size coordinate is
        // outside). The window's (logical integer) size is also rounded to physical pixels
        // (potentially, upwards).
        //
        // So, subtract one physical pixel to ensure the pointer ends up inside.
        let pixel = 1. / output.current_scale().fractional_scale();
        let output_geo = self.niri.global_space.output_geometry(output).unwrap();
        let mut rect = rect;
        rect.loc += output_geo.loc.to_f64();
        rect.size.w = f64::max(0., rect.size.w - pixel);
        rect.size.h = f64::max(0., rect.size.h - pixel);

        Point::from((
            pos.x.clamp(rect.loc.x, rect.loc.x + rect.size.w),
            pos.y.clamp(rect.loc.y, rect.loc.y + rect.size.h),
        ))
    }

    fn on_pointer_motion<I: InputBackend>(&mut self, event: I::PointerMotionEvent) {
        let was_inside_hot_corner = self.niri.pointer_inside_hot_corner;
        // Any of the early returns here mean that the pointer is not inside the hot corner.
        self.niri.pointer_inside_hot_corner = false;

        // We need an output to be able to move the pointer.
        if self.niri.global_space.outputs().next().is_none() {
            return;
        }

        let serial = SERIAL_COUNTER.next_serial();

        let pointer = self.niri.seat.get_pointer().unwrap();
        let pos = pointer.current_location();

        // Relative motion is scaled by the pointer presentation transform of the output under
        // the current pointer position. This matches the visible pointer presentation: the
        // effective desktop zoom normally, the identity while the session is locked.
        let source_output = self.niri.global_space.output_under(pos).next();
        let zoom_level = source_output
            .map(|output| self.niri.pointer_presentation_transform(output).factor())
            .unwrap_or(1.);
        let delta = event.delta().downscale(zoom_level);
        let delta_unaccel = event.delta_unaccel().downscale(zoom_level);

        // We have an output, so we can compute the new location and focus.
        let mut new_pos = pos + delta;

        // We received an event for the regular pointer, so show it now.
        self.niri.pointer_visibility = PointerVisibility::Visible;
        self.niri.tablet_cursor_location = None;

        // Check if we have an active pointer constraint.
        //
        // FIXME: ideally this should use the pointer focus with up-to-date global location.
        let mut pointer_confined = None;
        if let Some(under) = &self.niri.pointer_contents.surface {
            // No need to check if the pointer focus surface matches, because here we're checking
            // for an already-active constraint, and the constraint is deactivated when the focused
            // surface changes.
            let pos_within_surface = pos - under.1;

            let mut pointer_locked = false;
            with_pointer_constraint(&under.0, &pointer, |constraint| {
                let Some(constraint) = constraint else { return };
                if !constraint.is_active() {
                    return;
                }

                // Constraint does not apply if not within region.
                if let Some(region) = constraint.region() {
                    if !region.contains(pos_within_surface.to_i32_round()) {
                        return;
                    }
                }

                match &*constraint {
                    PointerConstraint::Locked(_locked) => {
                        pointer_locked = true;
                    }
                    PointerConstraint::Confined(confine) => {
                        pointer_confined = Some((under.clone(), confine.region().cloned()));
                    }
                }
            });

            // If the pointer is locked, only send relative motion.
            if pointer_locked {
                pointer.relative_motion(
                    self,
                    Some(under.clone()),
                    &RelativeMotionEvent {
                        delta,
                        delta_unaccel,
                        time: event.time(),
                    },
                );

                pointer.frame(self);

                // I guess a redraw to hide the tablet cursor could be nice? Doesn't matter too
                // much here I think.
                return;
            }
        }

        // Warp pointer across the screen during the spatial movement grabs.
        let spatial_grab = pointer.with_grab(|_, grab| {
            let grab = grab.as_any();
            if let Some(grab) = grab.downcast_ref::<SpatialMovementGrab>() {
                if let Some(output) = grab.view_offset_output() {
                    return Some((output.clone(), true));
                } else if let Some(output) = grab.workspace_switch_output() {
                    return Some((output.clone(), false));
                }
            } else if let Some(grab) = grab.downcast_ref::<MoveGrab>() {
                if let Some(output) = grab.view_offset_output() {
                    return Some((output.clone(), true));
                }
            }
            None
        });
        let spatial_grab = spatial_grab.flatten();
        if spatial_grab.is_none() {
            // Cross output boundaries in displayed space, then enter the destination's
            // existing viewport. Source-scaled content coordinates are not destination input.
            let display = if zoom_level == 1. {
                new_pos
            } else {
                self.niri.display_position_for_content(pos) + event.delta()
            };
            if let Some((output, local)) = self.niri.output_under(display) {
                if Some(output) != source_output {
                    let origin = self.niri.global_space.output_geometry(output).unwrap().loc;
                    new_pos = origin.to_f64()
                        + self
                            .niri
                            .pointer_presentation_transform(output)
                            .apply_inverse(local);
                }
            }
        }
        if let Some((output, horizontal)) = spatial_grab {
            if let Some(geo) = self.niri.global_space.output_geometry(&output) {
                let geo = geo.to_f64();
                if horizontal {
                    new_pos.x = (new_pos.x - geo.loc.x).rem_euclid(geo.size.w) + geo.loc.x;
                    new_pos.y = new_pos.y.clamp(geo.loc.y, geo.loc.y + geo.size.h - 1.);
                } else {
                    new_pos.x = new_pos.x.clamp(geo.loc.x, geo.loc.x + geo.size.w - 1.);
                    new_pos.y = (new_pos.y - geo.loc.y).rem_euclid(geo.size.h) + geo.loc.y;
                }
            }
        }

        if self
            .niri
            .global_space
            .output_under(new_pos)
            .next()
            .is_none()
        {
            // We ended up outside the outputs and need to clip the movement.
            if let Some(output) = self.niri.global_space.output_under(pos).next() {
                // The pointer was previously on some output. Clip the movement against its
                // boundaries.
                let geom = self.niri.global_space.output_geometry(output).unwrap();
                new_pos.x = new_pos
                    .x
                    .clamp(geom.loc.x as f64, (geom.loc.x + geom.size.w - 1) as f64);
                new_pos.y = new_pos
                    .y
                    .clamp(geom.loc.y as f64, (geom.loc.y + geom.size.h - 1) as f64);
            } else {
                // The pointer was not on any output in the first place. Find one for it.
                // Let's do the simple thing and just put it on the first output.
                let output = self.niri.global_space.outputs().next().unwrap();
                let geom = self.niri.global_space.output_geometry(output).unwrap();
                new_pos = center(geom).to_f64();
            }
        }

        new_pos = self.maybe_clamp_to_window_grabbing_mouse(new_pos);

        // While the zoom is locked, the viewport stays fixed and the pointer cannot leave the
        // content it currently displays. The owning output is the one under the previous
        // pointer position.
        if let Some(output) = source_output {
            new_pos = self.clamp_pointer_to_locked_viewport(new_pos, output);
        }

        let display_pos = self.niri.display_position_for_content(new_pos);

        if let Some(output) = self.niri.screenshot_ui.motion_output() {
            let geom = self.niri.global_space.output_geometry(output).unwrap();
            let point = (display_pos - geom.loc.to_f64())
                .to_physical(output.current_scale().fractional_scale())
                .to_i32_round::<i32>();

            self.niri.screenshot_ui.pointer_motion(point, None);
        }

        if let Some(mru_output) = self.niri.window_mru_ui.output() {
            if let Some((output, pos_within_output)) = self.niri.output_under(display_pos) {
                if mru_output == output {
                    self.niri.window_mru_ui.pointer_motion(pos_within_output);
                }
            }
        }

        let under = self.niri.contents_under(new_pos);

        // Handle confined pointer.
        if let Some((focus_surface, region)) = pointer_confined {
            let mut prevent = false;

            // Prevent the pointer from leaving the focused surface.
            if Some(&focus_surface.0) != under.surface.as_ref().map(|(s, _)| s) {
                prevent = true;
            }

            // Prevent the pointer from leaving the confine region, if any.
            if let Some(region) = region {
                let new_pos_within_surface = new_pos - focus_surface.1;
                if !region.contains(new_pos_within_surface.to_i32_round()) {
                    prevent = true;
                }
            }

            if prevent {
                pointer.relative_motion(
                    self,
                    Some(focus_surface),
                    &RelativeMotionEvent {
                        delta,
                        delta_unaccel,
                        time: event.time(),
                    },
                );

                pointer.frame(self);

                return;
            }
        }

        if !pointer.is_grabbed() {
            self.niri.handle_focus_follows_mouse(pos, &under);
        }

        self.niri.pointer_contents.clone_from(&under);

        pointer.motion(
            self,
            under.surface.clone(),
            &MotionEvent {
                location: new_pos,
                serial,
                time: event.time(),
            },
        );

        // Move the zoomed viewport to follow the accepted pointer position. This is a camera
        // movement, not a cursor movement, so it does not produce another pointer motion.
        self.update_zoom_focal_for_cursor(pointer.current_location(), None);

        pointer.relative_motion(
            self,
            under.surface,
            &RelativeMotionEvent {
                delta,
                delta_unaccel,
                time: event.time(),
            },
        );

        pointer.frame(self);

        // contents_under() will return no surface when the hot corner should trigger, so
        // pointer.motion() will set the current focus to None.
        if under.hot_corner && pointer.current_focus().is_none() {
            if !was_inside_hot_corner
                && pointer
                    .with_grab(|_, grab| grab_allows_hot_corner(grab))
                    .unwrap_or(true)
            {
                self.toggle_overview();
            }
            self.niri.pointer_inside_hot_corner = true;
        }

        // Activate a new confinement if necessary.
        self.niri.maybe_activate_pointer_constraint();

        // Inform the layout of an ongoing DnD operation.
        let is_dnd_grab = pointer
            .with_grab(|_, grab| Self::is_dnd_grab(grab.as_any()))
            .unwrap_or(false);
        if is_dnd_grab {
            if let Some((output, pos_within_output)) = self.niri.output_under(new_pos) {
                let output = output.clone();
                let pos_within_output = self
                    .niri
                    .scene_position_within_output(&output, pos_within_output);
                self.niri.layout.dnd_update(output, pos_within_output);
            }
        }

        // Notify a11y.
        #[cfg(feature = "dbus")]
        self.a11y_notify_pointer_motion();

        // Redraw to update the cursor position.
        // FIXME: redraw only outputs overlapping the cursor.
        self.niri.queue_redraw_all();
    }

    fn on_pointer_motion_absolute<I: InputBackend>(
        &mut self,
        event: I::PointerMotionAbsoluteEvent,
    ) {
        let was_inside_hot_corner = self.niri.pointer_inside_hot_corner;
        // Any of the early returns here mean that the pointer is not inside the hot corner.
        self.niri.pointer_inside_hot_corner = false;

        let Some(location) = self.compute_absolute_location(&event, None) else {
            return;
        };
        let pos = location
            .output
            .as_ref()
            .map(|output| self.clamp_pointer_to_locked_viewport(location.content, output))
            .unwrap_or(location.content);

        let serial = SERIAL_COUNTER.next_serial();

        let pointer = self.niri.seat.get_pointer().unwrap();

        if let Some(output) = self.niri.screenshot_ui.motion_output() {
            let geom = self.niri.global_space.output_geometry(output).unwrap();
            let point = (location.display - geom.loc.to_f64())
                .to_physical(output.current_scale().fractional_scale())
                .to_i32_round::<i32>();

            self.niri.screenshot_ui.pointer_motion(point, None);
        }

        if let Some(mru_output) = self.niri.window_mru_ui.output() {
            if let Some((output, pos_within_output)) = self.niri.output_under(location.display) {
                if mru_output == output {
                    self.niri.window_mru_ui.pointer_motion(pos_within_output);
                }
            }
        }

        let under = self.niri.contents_under(pos);

        if !pointer.is_grabbed() {
            let prev_location = pointer.current_location();
            self.niri.handle_focus_follows_mouse(prev_location, &under);
        }

        self.niri.pointer_contents.clone_from(&under);

        pointer.motion(
            self,
            under.surface,
            &MotionEvent {
                location: pos,
                serial,
                time: event.time(),
            },
        );
        self.update_zoom_focal_for_cursor(pointer.current_location(), location.output.as_ref());

        pointer.frame(self);

        // contents_under() will return no surface when the hot corner should trigger, so
        // pointer.motion() will set the current focus to None.
        if under.hot_corner && pointer.current_focus().is_none() {
            if !was_inside_hot_corner
                && pointer
                    .with_grab(|_, grab| grab_allows_hot_corner(grab))
                    .unwrap_or(true)
            {
                self.toggle_overview();
            }
            self.niri.pointer_inside_hot_corner = true;
        }

        self.niri.maybe_activate_pointer_constraint();

        // We moved the pointer, show it.
        self.niri.pointer_visibility = PointerVisibility::Visible;

        // We moved the regular pointer, so show it now.
        self.niri.tablet_cursor_location = None;

        // Inform the layout of an ongoing DnD operation.
        let is_dnd_grab = pointer
            .with_grab(|_, grab| Self::is_dnd_grab(grab.as_any()))
            .unwrap_or(false);
        if is_dnd_grab {
            if let Some((output, pos_within_output)) = self.niri.output_under(pos) {
                let output = output.clone();
                let pos_within_output = self
                    .niri
                    .scene_position_within_output(&output, pos_within_output);
                self.niri.layout.dnd_update(output, pos_within_output);
            }
        }

        // Notify a11y.
        #[cfg(feature = "dbus")]
        self.a11y_notify_pointer_motion();

        // Redraw to update the cursor position.
        // FIXME: redraw only outputs overlapping the cursor.
        self.niri.queue_redraw_all();
    }

    fn find_pointer_bind(
        &mut self,
        mod_key: ModKey,
        trigger: Trigger,
        mods: ModifiersState,
    ) -> Option<Bind> {
        let modifiers = modifiers_from_state(mods);

        let config = self.niri.config.borrow();
        let bindings = make_binds_iter(
            &config,
            &self.niri.screenshot_ui,
            &mut self.niri.window_mru_ui,
            &self.niri.xx_hotkey_state,
            #[cfg(feature = "dbus")]
            &self.niri.global_shortcuts_portal_binds,
            self.niri.keyboard_focus.is_overview(),
            modifiers,
        );

        find_configured_bind(bindings, mod_key, trigger, mods)
    }

    fn on_pointer_button<I: InputBackend>(&mut self, event: I::PointerButtonEvent) {
        let pointer = self.niri.seat.get_pointer().unwrap();

        let serial = SERIAL_COUNTER.next_serial();

        let button = event.button();

        let button_code = event.button_code();

        let button_state = event.state();

        let mod_key = self.backend.mod_key(&self.niri.config.borrow());

        if self.niri.region_selection.is_some() {
            if ButtonState::Released == button_state {
                if let Some(bind) = self.niri.pending_mouse_release_binds.remove(&button_code) {
                    self.niri.suppressed_buttons.remove(&button_code);
                    self.handle_bind(bind, false, event.time());
                    return;
                }
                if self.niri.suppressed_buttons.remove(&button_code) {
                    return;
                }
            } else {
                self.niri.cancel_interrupted_release_binds();
            }
            pointer.button(
                self,
                &ButtonEvent {
                    button: button_code,
                    state: button_state,
                    serial,
                    time: event.time(),
                },
            );
            pointer.frame(self);
            return;
        }
        let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
        let modifiers = modifiers_from_state(mods);
        let mod_down = modifiers.contains(mod_key.to_modifiers());

        if ButtonState::Released == button_state {
            if let Some(bind) = self.niri.pending_mouse_release_binds.remove(&button_code) {
                self.niri.suppressed_buttons.remove(&button_code);
                self.handle_bind(bind, false, event.time());
                return;
            }
        }

        if self.niri.suppressed_buttons.remove(&button_code) {
            return;
        }

        if ButtonState::Pressed == button_state {
            self.niri.cancel_interrupted_release_binds();

            let mut is_mru_open = false;
            if let Some(mru_output) = self.niri.window_mru_ui.output() {
                is_mru_open = true;
                if let Some(MouseButton::Left) = button {
                    // The MRU UI works in displayed coordinates, same as
                    // pointer motion and tablet/touch pointer_motion.
                    let pos = pointer.current_location();
                    let display_pos = self.niri.display_position_for_content(pos);

                    let id = self
                        .niri
                        .output_under(display_pos)
                        .and_then(|(output, pos)| (mru_output == output).then_some(pos))
                        .and_then(|pos| self.niri.window_mru_ui.pointer_motion(pos));
                    if id.is_some() {
                        self.confirm_mru();
                    } else {
                        self.niri.cancel_mru();
                    }

                    self.niri.suppressed_buttons.insert(button_code);
                    return;
                }
            }

            if is_mru_open
                || self.niri.screenshot_ui.is_open()
                || self.niri.mods_with_mouse_binds.contains(&modifiers)
                || self.niri.xx_hotkey_state.has_mouse_bind(modifiers)
            {
                if let Some(bind) = match button {
                    // Screenshot UI takes precedence over binds.
                    Some(MouseButton::Left) if self.niri.screenshot_ui.is_open() => None,
                    Some(MouseButton::Left) => Some(Trigger::MouseLeft),
                    Some(MouseButton::Right) => Some(Trigger::MouseRight),
                    Some(MouseButton::Middle) => Some(Trigger::MouseMiddle),
                    Some(MouseButton::Back) => Some(Trigger::MouseBack),
                    Some(MouseButton::Forward) => Some(Trigger::MouseForward),
                    _ => None,
                }
                .and_then(|trigger| self.find_pointer_bind(mod_key, trigger, mods))
                {
                    self.niri.suppressed_buttons.insert(button_code);
                    if should_record_release_bind(
                        &bind,
                        self.niri.is_locked(),
                        self.niri.screenshot_ui.is_open(),
                        &self.niri.bind_cooldown_timers,
                    ) {
                        self.niri
                            .pending_mouse_release_binds
                            .insert(button_code, bind.clone());
                    }
                    if bind.has_press() {
                        self.handle_bind(bind.clone(), true, event.time());
                    }
                    return;
                }
            }

            // We received an event for the regular pointer, so show it now.
            self.niri.pointer_visibility = PointerVisibility::Visible;
            self.niri.tablet_cursor_location = None;

            let is_overview_open = self.niri.layout.is_overview_open();

            if is_overview_open && !pointer.is_grabbed() && button == Some(MouseButton::Right) {
                if let Some((output, ws)) = self.niri.workspace_under_cursor(true) {
                    let ws_id = ws.id();
                    let ws_idx = self.niri.layout.find_workspace_by_id(ws_id).unwrap().0;

                    self.niri.layout.focus_output(&output);

                    let location = pointer.current_location();
                    let start_data = PointerGrabStartData {
                        focus: None,
                        button: button_code,
                        location,
                    };
                    self.niri
                        .layout
                        .view_offset_gesture_begin(&output, Some(ws_idx), false);
                    let grab = SpatialMovementGrab::new(start_data, output, ws_id, true);
                    pointer.set_grab(self, grab, serial, Focus::Clear);
                    self.niri
                        .cursor_manager
                        .set_cursor_image(CursorImageStatus::Named(CursorIcon::AllScroll));

                    // FIXME: granular.
                    self.niri.queue_redraw_all();
                    return;
                }
            }

            if button == Some(MouseButton::Middle)
                && !pointer.is_grabbed()
                && mod_down
                && !self.niri.is_locked()
                && !self.niri.screenshot_ui.is_open()
            {
                let output_ws = if is_overview_open {
                    self.niri.workspace_under_cursor(true)
                } else {
                    // We don't want to accidentally "catch" the wrong workspace during
                    // animations.
                    self.niri.output_under_cursor().and_then(|output| {
                        let mon = self.niri.layout.monitor_for_output(&output)?;
                        Some((output, mon.active_workspace_ref()))
                    })
                };

                if let Some((output, ws)) = output_ws {
                    let ws_id = ws.id();

                    self.niri.layout.focus_output(&output);

                    let location = pointer.current_location();
                    let start_data = PointerGrabStartData {
                        focus: None,
                        button: button_code,
                        location,
                    };
                    let grab = SpatialMovementGrab::new(start_data, output, ws_id, false);
                    pointer.set_grab(self, grab, serial, Focus::Clear);
                    self.niri
                        .cursor_manager
                        .set_cursor_image(CursorImageStatus::Named(CursorIcon::AllScroll));

                    // FIXME: granular.
                    self.niri.queue_redraw_all();

                    // Don't activate the window under the cursor to avoid unnecessary
                    // scrolling when e.g. Mod+MMB clicking on a partially off-screen window.
                    return;
                }
            }

            if let Some(mapped) = self.niri.window_under_cursor() {
                let window = mapped.window.clone();

                // Check if we need to start an interactive move.
                if button == Some(MouseButton::Left) && !pointer.is_grabbed() {
                    if is_overview_open || mod_down {
                        let location = pointer.current_location();

                        if !is_overview_open {
                            self.niri.layout.activate_window(&window);
                        }

                        let start_data = PointerGrabStartData {
                            focus: None,
                            button: button_code,
                            location,
                        };
                        let start_data = AnyStartData::Pointer(start_data);
                        let icon = CursorIcon::Grabbing;
                        if let Some(grab) =
                            MoveGrab::new(self, start_data, window.clone(), false, Some(icon))
                        {
                            pointer.set_grab(self, grab, serial, Focus::Clear);

                            // Set the cursor to Grabbing right away for Mod+LMB since it doesn't
                            // do any other gesture.
                            //
                            // In the overview, we click to activate window and close the overview,
                            // in this case setting the cursor right away would be distracting.
                            if !is_overview_open {
                                self.niri
                                    .cursor_manager
                                    .set_cursor_image(CursorImageStatus::Named(icon));
                            }
                        }
                    }
                }
                // Check if we need to start an interactive resize.
                else if button == Some(MouseButton::Right) && !pointer.is_grabbed() && mod_down {
                    let location = pointer.current_location();
                    let (output, pos_within_output) = self.niri.output_under(location).unwrap();
                    let edges = self
                        .niri
                        .layout
                        .resize_edges_under(
                            output,
                            self.niri
                                .scene_position_within_output(output, pos_within_output),
                        )
                        .unwrap_or(ResizeEdge::empty());

                    if !edges.is_empty() {
                        // See if we got a double resize-click gesture.
                        // FIXME: deduplicate with resize_request in xdg-shell somehow.
                        let time = get_monotonic_time();
                        let last_cell = mapped.last_interactive_resize_start();
                        let mut last = last_cell.get();
                        last_cell.set(Some((time, edges)));

                        // Floating windows don't have either of the double-resize-click
                        // gestures, so just allow it to resize.
                        if mapped.is_floating() {
                            last = None;
                            last_cell.set(None);
                        }

                        if let Some((last_time, last_edges)) = last {
                            if time.saturating_sub(last_time) <= DOUBLE_CLICK_TIME {
                                // Allow quick resize after a triple click.
                                last_cell.set(None);

                                let intersection = edges.intersection(last_edges);
                                if intersection.intersects(ResizeEdge::LEFT_RIGHT) {
                                    // FIXME: don't activate once we can pass specific windows
                                    // to actions.
                                    self.niri.layout.activate_window(&window);
                                    self.niri.layout.toggle_full_width();
                                }
                                if intersection.intersects(ResizeEdge::TOP_BOTTOM) {
                                    self.niri.layout.activate_window(&window);
                                    self.niri.layout.reset_window_height(Some(&window));
                                }
                                // FIXME: granular.
                                self.niri.queue_redraw_all();
                                return;
                            }
                        }

                        self.niri.layout.activate_window(&window);

                        if self
                            .niri
                            .layout
                            .interactive_resize_begin(window.clone(), edges)
                        {
                            let start_data = PointerGrabStartData {
                                focus: None,
                                button: button_code,
                                location,
                            };
                            let start_data = AnyStartData::Pointer(start_data);
                            let grab = ResizeGrab::new(start_data, window.clone());
                            pointer.set_grab(self, grab, serial, Focus::Clear);
                            self.niri
                                .cursor_manager
                                .set_cursor_image(CursorImageStatus::Named(edges.cursor_icon()));
                        }
                    }
                }

                if !is_overview_open {
                    self.niri.layout.activate_window(&window);
                }

                // FIXME: granular.
                self.niri.queue_redraw_all();
            } else if let Some((output, ws)) = is_overview_open
                .then(|| self.niri.workspace_under_cursor(false))
                .flatten()
            {
                let ws_idx = self.niri.layout.find_workspace_by_id(ws.id()).unwrap().0;

                self.niri.layout.focus_output(&output);
                self.niri.layout.toggle_overview_to_workspace(ws_idx);

                // FIXME: granular.
                self.niri.queue_redraw_all();
            } else if let Some(output) = self.niri.output_under_cursor() {
                self.niri.layout.focus_output(&output);

                // FIXME: granular.
                self.niri.queue_redraw_all();
            }
        };

        self.update_pointer_contents();

        if ButtonState::Pressed == button_state {
            let layer_under = self.niri.pointer_contents.layer.clone();
            self.niri.focus_layer_surface_if_on_demand(layer_under);
        }

        if button == Some(MouseButton::Left) && self.niri.screenshot_ui.is_open() {
            if button_state == ButtonState::Pressed {
                // The screenshot UI works in displayed coordinates, same as
                // pointer motion and tablet/touch pointer_down.
                let pos = pointer.current_location();
                let display_pos = self.niri.display_position_for_content(pos);

                // If we'll be moving the existing selection, use the selection output.
                let output = if mod_down {
                    self.niri.screenshot_ui.selection_output()
                } else {
                    self.niri.output_under(display_pos).map(|(out, _)| out)
                };

                if let Some(output) = output.cloned() {
                    let geom = self.niri.global_space.output_geometry(&output).unwrap();
                    let point = (display_pos - geom.loc.to_f64())
                        .to_physical(output.current_scale().fractional_scale())
                        .to_i32_round();

                    if self
                        .niri
                        .screenshot_ui
                        .pointer_down(output, point, None, mod_down)
                    {
                        self.niri.queue_redraw_all();
                    }
                }
            } else if let Some(capture) = self.niri.screenshot_ui.pointer_up(None) {
                match capture {
                    EditorOutcome::Save => self.confirm_screenshot(ExportRequest::Save {
                        path: None,
                        format: None,
                        quality: None,
                    }),
                    EditorOutcome::Copy => self.confirm_screenshot(ExportRequest::ClipboardOnly),
                    EditorOutcome::Changed => self.niri.queue_redraw_all(),
                }
            }
        }

        pointer.button(
            self,
            &ButtonEvent {
                button: button_code,
                state: button_state,
                serial,
                time: event.time(),
            },
        );
        pointer.frame(self);
    }

    fn on_pointer_axis<I: InputBackend>(&mut self, event: I::PointerAxisEvent) {
        if self.niri.region_selection.is_some() {
            return;
        }
        self.niri.cancel_interrupted_release_binds();

        // While the screenshot UI is open, wheel and touchpad scrolls are
        // consumed: they go through the configured bind search (editor-local
        // binds win over ordinary ones), and anything unbound is swallowed so
        // neither desktop zoom nor clients see them.
        let source = event.source();
        if self.niri.screenshot_ui.is_open() {
            let (pos_x, neg_x, pos_y, neg_y) = match source {
                AxisSource::Wheel => (
                    Trigger::WheelScrollRight,
                    Trigger::WheelScrollLeft,
                    Trigger::WheelScrollDown,
                    Trigger::WheelScrollUp,
                ),
                AxisSource::Finger => (
                    Trigger::TouchpadScrollRight,
                    Trigger::TouchpadScrollLeft,
                    Trigger::TouchpadScrollDown,
                    Trigger::TouchpadScrollUp,
                ),
                _ => return,
            };

            let amount = |axis| match source {
                AxisSource::Finger => event.amount(axis),
                _ => event.amount_v120(axis),
            };
            let horizontal = amount(Axis::Horizontal).unwrap_or(0.);
            let vertical = amount(Axis::Vertical).unwrap_or(0.);

            let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
            let mod_key = self.backend.mod_key(&self.niri.config.borrow());

            let (h_ticks, v_ticks, binds) = {
                let binds = (
                    self.find_pointer_bind(mod_key, pos_x, mods),
                    self.find_pointer_bind(mod_key, neg_x, mods),
                    self.find_pointer_bind(mod_key, pos_y, mods),
                    self.find_pointer_bind(mod_key, neg_y, mods),
                );

                // Preserve the source units: v120 for wheels, pixels for fingers.
                let (h_tracker, v_tracker) = if pos_x == Trigger::WheelScrollRight {
                    (
                        &mut self.niri.horizontal_wheel_tracker,
                        &mut self.niri.vertical_wheel_tracker,
                    )
                } else {
                    (
                        &mut self.niri.horizontal_finger_scroll_tracker,
                        &mut self.niri.vertical_finger_scroll_tracker,
                    )
                };
                (
                    h_tracker.accumulate(horizontal),
                    v_tracker.accumulate(vertical),
                    binds,
                )
            };
            let (pos_x_bind, neg_x_bind, pos_y_bind, neg_y_bind) = binds;
            let mut run = |bind: &Option<Bind>, ticks: i8| {
                if let Some(bind) = bind {
                    for _ in 0..ticks.unsigned_abs() {
                        self.handle_bind(bind.clone(), true, event.time());
                    }
                }
            };
            run(&pos_x_bind, h_ticks.max(0));
            run(&neg_x_bind, h_ticks.min(0));
            run(&pos_y_bind, v_ticks.max(0));
            run(&neg_y_bind, v_ticks.min(0));
            return;
        }
        let pointer = &self.niri.seat.get_pointer().unwrap();

        let mod_key = self.backend.mod_key(&self.niri.config.borrow());

        // We received an event for the regular pointer, so show it now. This is also needed for
        // update_pointer_contents() below to return the real contents, necessary for the pointer
        // axis event to reach the window.
        self.niri.pointer_visibility = PointerVisibility::Visible;
        self.niri.tablet_cursor_location = None;

        let timestamp = Duration::from_micros(event.time().micros());

        let horizontal_amount_v120 = event.amount_v120(Axis::Horizontal);
        let vertical_amount_v120 = event.amount_v120(Axis::Vertical);

        let mut horizontal_amount = event.amount(Axis::Horizontal).unwrap_or_else(|| {
            // Winit backend, discrete scrolling.
            horizontal_amount_v120.unwrap_or(0.0) / 120. * 15.
        });
        let mut vertical_amount = event.amount(Axis::Vertical).unwrap_or_else(|| {
            // Winit backend, discrete scrolling.
            vertical_amount_v120.unwrap_or(0.0) / 120. * 15.
        });

        // Check the contents before updating them as pointer binds are supposed to act on the
        // previous focus.
        //
        // Recompute rather than using self.niri.pointer_contents in order to take into account
        // making the pointer visible and unsetting the tablet cursor location.
        let should_handle_in_overview = self
            .niri
            .contents_under(pointer.current_location())
            .overview;

        let is_mru_open = self.niri.window_mru_ui.is_open();

        // Handle wheel scroll bindings.
        if source == AxisSource::Wheel {
            // If we have a scroll bind with current modifiers, then accumulate and don't pass to
            // Wayland. If there's no bind, reset the accumulator.
            let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
            let modifiers = modifiers_from_state(mods);
            let use_builtin_bindings = should_handle_in_overview || is_mru_open;

            if use_builtin_bindings
                || self
                    .niri
                    .mods_with_horizontal_wheel_binds
                    .contains(&modifiers)
            {
                let horizontal = horizontal_amount_v120.unwrap_or(0.);
                let ticks = self.niri.horizontal_wheel_tracker.accumulate(horizontal);
                if ticks != 0 {
                    let (bind_left, bind_right) =
                        if should_handle_in_overview && modifiers.is_empty() {
                            let bind_left = Some(Bind {
                                key: Key {
                                    trigger: Trigger::WheelScrollLeft,
                                    modifiers: Modifiers::empty(),
                                },
                                action: BoundAction::Press(Action::FocusColumnLeftUnderMouse),
                                repeat: true,
                                pass_through: None,
                                cooldown: None,
                                allow_when_locked: false,
                                allow_inhibiting: false,
                                hotkey_overlay_title: None,
                            });
                            let bind_right = Some(Bind {
                                key: Key {
                                    trigger: Trigger::WheelScrollRight,
                                    modifiers: Modifiers::empty(),
                                },
                                action: BoundAction::Press(Action::FocusColumnRightUnderMouse),
                                repeat: true,
                                pass_through: None,
                                cooldown: None,
                                allow_when_locked: false,
                                allow_inhibiting: false,
                                hotkey_overlay_title: None,
                            });
                            (bind_left, bind_right)
                        } else {
                            (
                                self.find_pointer_bind(mod_key, Trigger::WheelScrollLeft, mods),
                                self.find_pointer_bind(mod_key, Trigger::WheelScrollRight, mods),
                            )
                        };

                    if let Some(right) = bind_right {
                        for _ in 0..ticks {
                            self.handle_bind(right.clone(), true, event.time());
                        }
                    }
                    if let Some(left) = bind_left {
                        for _ in ticks..0 {
                            self.handle_bind(left.clone(), true, event.time());
                        }
                    }
                }

                horizontal_amount = 0.0;
            } else {
                self.niri.horizontal_wheel_tracker.reset();
            }

            if use_builtin_bindings
                || self
                    .niri
                    .mods_with_vertical_wheel_binds
                    .contains(&modifiers)
            {
                let vertical = vertical_amount_v120.unwrap_or(0.);
                let ticks = self.niri.vertical_wheel_tracker.accumulate(vertical);
                if ticks != 0 {
                    let (bind_up, bind_down) = if should_handle_in_overview && modifiers.is_empty()
                    {
                        let bind_up = Some(Bind {
                            key: Key {
                                trigger: Trigger::WheelScrollUp,
                                modifiers: Modifiers::empty(),
                            },
                            action: BoundAction::Press(Action::FocusWorkspaceUpUnderMouse),
                            repeat: true,
                            pass_through: None,
                            cooldown: Some(Duration::from_millis(50)),
                            allow_when_locked: false,
                            allow_inhibiting: false,
                            hotkey_overlay_title: None,
                        });
                        let bind_down = Some(Bind {
                            key: Key {
                                trigger: Trigger::WheelScrollDown,
                                modifiers: Modifiers::empty(),
                            },
                            action: BoundAction::Press(Action::FocusWorkspaceDownUnderMouse),
                            repeat: true,
                            pass_through: None,
                            cooldown: Some(Duration::from_millis(50)),
                            allow_when_locked: false,
                            allow_inhibiting: false,
                            hotkey_overlay_title: None,
                        });
                        (bind_up, bind_down)
                    } else if should_handle_in_overview && modifiers == Modifiers::SHIFT {
                        let bind_up = Some(Bind {
                            key: Key {
                                trigger: Trigger::WheelScrollUp,
                                modifiers: Modifiers::empty(),
                            },
                            action: BoundAction::Press(Action::FocusColumnLeftUnderMouse),
                            repeat: true,
                            pass_through: None,
                            cooldown: Some(Duration::from_millis(50)),
                            allow_when_locked: false,
                            allow_inhibiting: false,
                            hotkey_overlay_title: None,
                        });
                        let bind_down = Some(Bind {
                            key: Key {
                                trigger: Trigger::WheelScrollDown,
                                modifiers: Modifiers::empty(),
                            },
                            action: BoundAction::Press(Action::FocusColumnRightUnderMouse),
                            repeat: true,
                            pass_through: None,
                            cooldown: Some(Duration::from_millis(50)),
                            allow_when_locked: false,
                            allow_inhibiting: false,
                            hotkey_overlay_title: None,
                        });
                        (bind_up, bind_down)
                    } else {
                        (
                            self.find_pointer_bind(mod_key, Trigger::WheelScrollUp, mods),
                            self.find_pointer_bind(mod_key, Trigger::WheelScrollDown, mods),
                        )
                    };

                    if let Some(down) = bind_down {
                        for _ in 0..ticks {
                            self.handle_bind(down.clone(), true, event.time());
                        }
                    }
                    if let Some(up) = bind_up {
                        for _ in ticks..0 {
                            self.handle_bind(up.clone(), true, event.time());
                        }
                    }
                }

                vertical_amount = 0.0;
            } else {
                self.niri.vertical_wheel_tracker.reset();
            }

            if horizontal_amount == 0.0 && vertical_amount == 0.0 {
                return;
            }
        }
        // Handle touchpad and continuous scroll bindings.
        else if source == AxisSource::Finger || source == AxisSource::Continuous {
            let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
            let modifiers = modifiers_from_state(mods);

            let horizontal = event.amount(Axis::Horizontal).unwrap_or(0.);
            let vertical = event.amount(Axis::Vertical).unwrap_or(0.);

            if should_handle_in_overview && modifiers.is_empty() {
                let mut redraw = false;

                let action = self
                    .niri
                    .overview_scroll_swipe_gesture
                    .update(horizontal, vertical);
                let is_vertical = self.niri.overview_scroll_swipe_gesture.is_vertical();

                if action.end() {
                    if is_vertical {
                        redraw |= self
                            .niri
                            .layout
                            .workspace_switch_gesture_end(Some(true))
                            .is_some();
                    } else {
                        redraw |= self
                            .niri
                            .layout
                            .view_offset_gesture_end(Some(true))
                            .is_some();
                    }
                } else {
                    // Maybe begin, then update.
                    if is_vertical {
                        if action.begin() {
                            if let Some(output) = self.niri.output_under_cursor() {
                                self.niri
                                    .layout
                                    .workspace_switch_gesture_begin(&output, true);
                                redraw = true;
                            }
                        }

                        let res = self
                            .niri
                            .layout
                            .workspace_switch_gesture_update(vertical, timestamp, true);
                        if let Some(Some(_)) = res {
                            redraw = true;
                        }
                    } else {
                        if action.begin() {
                            if let Some((output, ws)) = self.niri.workspace_under_cursor(true) {
                                let ws_id = ws.id();
                                let ws_idx =
                                    self.niri.layout.find_workspace_by_id(ws_id).unwrap().0;

                                self.niri.layout.view_offset_gesture_begin(
                                    &output,
                                    Some(ws_idx),
                                    true,
                                );
                                redraw = true;
                            }
                        }

                        let res = self
                            .niri
                            .layout
                            .view_offset_gesture_update(horizontal, timestamp, true);
                        if let Some(Some(_)) = res {
                            redraw = true;
                        }
                    }
                }

                if redraw {
                    self.niri.queue_redraw_all();
                }

                return;
            } else {
                let mut redraw = false;
                if self.niri.overview_scroll_swipe_gesture.reset() {
                    if self.niri.overview_scroll_swipe_gesture.is_vertical() {
                        redraw |= self
                            .niri
                            .layout
                            .workspace_switch_gesture_end(Some(true))
                            .is_some();
                    } else {
                        redraw |= self
                            .niri
                            .layout
                            .view_offset_gesture_end(Some(true))
                            .is_some();
                    }
                }
                if redraw {
                    self.niri.queue_redraw_all();
                }
            }

            if is_mru_open || self.niri.mods_with_finger_scroll_binds.contains(&modifiers) {
                let ticks = self
                    .niri
                    .horizontal_finger_scroll_tracker
                    .accumulate(horizontal);
                if ticks != 0 {
                    let (bind_left, bind_right) = (
                        self.find_pointer_bind(mod_key, Trigger::TouchpadScrollLeft, mods),
                        self.find_pointer_bind(mod_key, Trigger::TouchpadScrollRight, mods),
                    );

                    if let Some(right) = bind_right {
                        for _ in 0..ticks {
                            self.handle_bind(right.clone(), true, event.time());
                        }
                    }
                    if let Some(left) = bind_left {
                        for _ in ticks..0 {
                            self.handle_bind(left.clone(), true, event.time());
                        }
                    }
                }

                let ticks = self
                    .niri
                    .vertical_finger_scroll_tracker
                    .accumulate(vertical);
                if ticks != 0 {
                    let (bind_up, bind_down) = (
                        self.find_pointer_bind(mod_key, Trigger::TouchpadScrollUp, mods),
                        self.find_pointer_bind(mod_key, Trigger::TouchpadScrollDown, mods),
                    );

                    if let Some(down) = bind_down {
                        for _ in 0..ticks {
                            self.handle_bind(down.clone(), true, event.time());
                        }
                    }
                    if let Some(up) = bind_up {
                        for _ in ticks..0 {
                            self.handle_bind(up.clone(), true, event.time());
                        }
                    }
                }

                return;
            } else {
                self.niri.horizontal_finger_scroll_tracker.reset();
                self.niri.vertical_finger_scroll_tracker.reset();
            }
        }

        self.update_pointer_contents();

        let device_scroll_factor = {
            let config = self.niri.config.borrow();
            match source {
                AxisSource::Wheel => config.input.mouse.scroll_factor,
                AxisSource::Finger => config.input.touchpad.scroll_factor,
                _ => None,
            }
        };

        // Get window-specific scroll factor
        let window_scroll_factor = pointer
            .current_focus()
            .map(|focused| self.niri.find_root_shell_surface(&focused))
            .and_then(|root| self.niri.layout.find_window_and_output(&root).unzip().0)
            .and_then(|window| window.rules().scroll_factor)
            .unwrap_or(1.);

        // Determine final scroll factors based on configuration
        let (horizontal_factor, vertical_factor) = device_scroll_factor
            .map(|x| x.h_v_factors())
            .unwrap_or((1.0, 1.0));
        let (horizontal_factor, vertical_factor) = (
            horizontal_factor * window_scroll_factor,
            vertical_factor * window_scroll_factor,
        );

        let horizontal_amount = horizontal_amount * horizontal_factor;
        let vertical_amount = vertical_amount * vertical_factor;

        let horizontal_amount_v120 = horizontal_amount_v120.map(|x| x * horizontal_factor);
        let vertical_amount_v120 = vertical_amount_v120.map(|x| x * vertical_factor);

        let mut frame = AxisFrame::new(event.time()).source(source);
        if horizontal_amount != 0.0 {
            frame = frame
                .relative_direction(Axis::Horizontal, event.relative_direction(Axis::Horizontal));
            frame = frame.value(Axis::Horizontal, horizontal_amount);
            if let Some(v120) = horizontal_amount_v120 {
                frame = frame.v120(Axis::Horizontal, v120 as i32);
            }
        }
        if vertical_amount != 0.0 {
            frame =
                frame.relative_direction(Axis::Vertical, event.relative_direction(Axis::Vertical));
            frame = frame.value(Axis::Vertical, vertical_amount);
            if let Some(v120) = vertical_amount_v120 {
                frame = frame.v120(Axis::Vertical, v120 as i32);
            }
        }

        if source == AxisSource::Finger || source == AxisSource::Continuous {
            if event.amount(Axis::Horizontal) == Some(0.0) {
                frame = frame.stop(Axis::Horizontal);
            }
            if event.amount(Axis::Vertical) == Some(0.0) {
                frame = frame.stop(Axis::Vertical);
            }
        }

        pointer.axis(self, frame);
        pointer.frame(self);
    }

    fn on_tablet_tool_axis<I: InputBackend>(&mut self, event: I::TabletToolAxisEvent)
    where
        I::Device: 'static, // Needed for downcasting.
    {
        let _ = self.update_tablet_tool::<I>(&event, true);
    }

    fn update_tablet_tool<I: InputBackend>(
        &mut self,
        event: &(impl Event<I> + TabletToolEvent<I>),
        send_frame: bool,
    ) -> Option<AbsoluteLocation>
    where
        I::Device: 'static,
    {
        let location = self.compute_tablet_location(event)?;
        let pos = location.content;

        if let Some(output) = self.niri.screenshot_ui.motion_output() {
            let geom = self.niri.global_space.output_geometry(output).unwrap();
            let point = (location.display - geom.loc.to_f64())
                .to_physical(output.current_scale().fractional_scale())
                .to_i32_round::<i32>();

            self.niri.screenshot_ui.pointer_motion(point, None);
        }

        if let Some(mru_output) = self.niri.window_mru_ui.output() {
            if let Some((output, pos_within_output)) = self.niri.output_under(location.display) {
                if mru_output == output {
                    self.niri.window_mru_ui.pointer_motion(pos_within_output);
                }
            }
        }

        let under = self.niri.contents_under(pos);

        let tablet_seat = self.niri.seat.tablet_seat();
        let tool = tablet_seat.get_tool(&event.tool());
        if let Some(tool) = tool {
            if !tool.is_grabbed() && self.niri.popup_grab.is_none() {
                let prev_location = self.niri.tablet_cursor_location.unwrap_or_else(|| {
                    // Do focus-follows-mouse when entering the tablet.
                    let pointer = self.niri.seat.get_pointer().unwrap();
                    pointer.current_location()
                });
                self.niri.handle_focus_follows_mouse(prev_location, &under);
            }

            let time = event.time();

            let frame = tablet::tool::AxisFrame {
                pressure: event.pressure_has_changed().then(|| event.pressure()),
                distance: event.distance_has_changed().then(|| event.distance()),
                tilt: event.tilt_has_changed().then(|| event.tilt()),
                rotation: event.rotation_has_changed().then(|| event.rotation()),
                slider: event.slider_has_changed().then(|| event.slider_position()),
                wheel: event
                    .wheel_has_changed()
                    .then(|| (event.wheel_delta(), event.wheel_delta_discrete())),
            };

            tool.motion(
                self,
                under.surface,
                &tablet::tool::MotionEvent {
                    location: pos,
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );

            // Set axis after motion to ensure it reaches the new focus surface.
            tool.axis(self, frame);

            if send_frame {
                tool.frame(self, time);
            }

            self.niri.pointer_visibility = PointerVisibility::Visible;
            self.niri.tablet_cursor_location = Some(pos);
        }

        // Redraw to update the cursor position.
        // FIXME: redraw only outputs overlapping the cursor.
        self.niri.queue_redraw_all();
        Some(location)
    }

    fn on_tablet_tool_tip<I: InputBackend>(&mut self, event: I::TabletToolTipEvent)
    where
        I::Device: 'static,
    {
        let tool = self.niri.seat.tablet_seat().get_tool(&event.tool());

        let Some(tool) = tool else {
            return;
        };

        let tip_state = event.tip_state();
        let tablet_location = if tip_state == TabletToolTipState::Down {
            // Tip events can come together with axis event data with no separate axis event.
            self.update_tablet_tool::<I>(&event, false)
        } else {
            None
        };

        let serial = SERIAL_COUNTER.next_serial();
        let time = event.time();

        match tip_state {
            TabletToolTipState::Down => {
                self.niri.cancel_interrupted_release_binds();

                if let Some(pos) = self.niri.tablet_cursor_location {
                    let under = self.niri.contents_under(pos);
                    let display_pos = tablet_location
                        .as_ref()
                        .map(|location| location.display)
                        .unwrap_or_else(|| self.niri.display_position_for_content(pos));

                    let mod_key = self.backend.mod_key(&self.niri.config.borrow());
                    let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
                    let modifiers = modifiers_from_state(mods);
                    let mod_down = modifiers.contains(mod_key.to_modifiers());

                    if self.niri.screenshot_ui.is_open() {
                        // If we'll be moving the existing selection, use the selection output.
                        let output = if mod_down {
                            self.niri.screenshot_ui.selection_output()
                        } else {
                            under.output.as_ref()
                        };

                        if let Some(output) = output.cloned() {
                            let geom = self.niri.global_space.output_geometry(&output).unwrap();
                            let point = (display_pos - geom.loc.to_f64())
                                .to_physical(output.current_scale().fractional_scale())
                                .to_i32_round();

                            if self
                                .niri
                                .screenshot_ui
                                .pointer_down(output, point, None, mod_down)
                            {
                                self.niri.queue_redraw_all();
                            }
                        }
                    } else if let Some(mru_output) = self.niri.window_mru_ui.output() {
                        if let Some((output, pos_within_output)) =
                            self.niri.output_under(display_pos)
                        {
                            if mru_output == output {
                                let id = self.niri.window_mru_ui.pointer_motion(pos_within_output);
                                if id.is_some() {
                                    self.confirm_mru();
                                } else {
                                    self.niri.cancel_mru();
                                }
                            } else {
                                self.niri.cancel_mru();
                            }
                        }
                    } else if !tool.is_grabbed() {
                        if under.overview && !mod_down && under.output.is_some() {
                            let (output, pos_within_output) = self.niri.output_under(pos).unwrap();
                            let pos_within_output = self
                                .niri
                                .scene_position_within_output(output, pos_within_output);
                            let output = output.clone();

                            let mut matched_narrow = true;
                            let mut ws = self.niri.workspace_under(false, pos);
                            if ws.is_none() {
                                matched_narrow = false;
                                ws = self.niri.workspace_under(true, pos);
                            }
                            let ws_id = ws.map(|(_, ws)| ws.id());

                            let mapped = self.niri.window_under(pos);
                            let window = mapped.map(|mapped| mapped.window.clone());

                            let start_data = TabletToolGrabStartData {
                                focus: None,
                                trigger: tablet::tool::GrabTrigger::Tip,
                                location: pos,
                            };
                            let start_data = AnyStartData::TabletTool(start_data);
                            let start_timestamp = Duration::from_micros(event.time().micros());
                            let grab = TouchOverviewGrab::new(
                                start_data,
                                start_timestamp,
                                output,
                                pos_within_output,
                                ws_id,
                                matched_narrow,
                                window,
                            );
                            tool.set_grab(self, grab, time, serial, Focus::Clear);
                        } else if let Some((window, _)) = under.window {
                            self.niri.layout.activate_window(&window);

                            // Check if we need to start a tablet tool move grab.
                            if mod_down {
                                let start_data = TabletToolGrabStartData {
                                    focus: None,
                                    trigger: tablet::tool::GrabTrigger::Tip,
                                    location: pos,
                                };
                                let start_data = AnyStartData::TabletTool(start_data);
                                let icon = CursorIcon::Grabbing;
                                if let Some(grab) = MoveGrab::new(
                                    self,
                                    start_data,
                                    window.clone(),
                                    true,
                                    Some(icon),
                                ) {
                                    tool.set_grab(self, grab, time, serial, Focus::Clear);
                                }
                            }

                            // FIXME: granular.
                            self.niri.queue_redraw_all();
                        } else if let Some(output) = under.output {
                            self.niri.layout.focus_output(&output);

                            // FIXME: granular.
                            self.niri.queue_redraw_all();
                        }
                        self.niri.focus_layer_surface_if_on_demand(under.layer);
                    }
                }

                tool.down(self, &tablet::tool::DownEvent { serial, time });
            }
            TabletToolTipState::Up => {
                if let Some(capture) = self.niri.screenshot_ui.pointer_up(None) {
                    match capture {
                        EditorOutcome::Save => self.confirm_screenshot(ExportRequest::Save {
                            path: None,
                            format: None,
                            quality: None,
                        }),
                        EditorOutcome::Copy => {
                            self.confirm_screenshot(ExportRequest::ClipboardOnly)
                        }
                        EditorOutcome::Changed => self.niri.queue_redraw_all(),
                    }
                }

                tool.up(self, &tablet::tool::UpEvent { serial, time });

                let _ = self.update_tablet_tool::<I>(&event, false);
            }
        }

        tool.frame(self, time);
    }

    fn on_tablet_tool_proximity<I: InputBackend>(&mut self, event: I::TabletToolProximityEvent)
    where
        I::Device: 'static, // Needed for downcasting.
    {
        let Some(location) = self.compute_tablet_location(&event) else {
            return;
        };
        let pos = location.content;

        let under = self.niri.contents_under(pos);

        let tablet_seat = self.niri.seat.tablet_seat();
        let display_handle = self.niri.display_handle.clone();
        let tool = tablet_seat
            .get_tool(&event.tool())
            .unwrap_or_else(|| tablet_seat.add_wp_tool(self, &display_handle, &event.tool()));
        let tablet = tablet_seat.get_tablet(&TabletDescriptor::from(&event.device()));
        if let Some(tablet) = tablet {
            let serial = SERIAL_COUNTER.next_serial();
            let time = event.time();

            match event.state() {
                ProximityState::In => {
                    if !tool.is_grabbed() && self.niri.popup_grab.is_none() {
                        let prev_location = self.niri.tablet_cursor_location.unwrap_or_else(|| {
                            // Do focus-follows-mouse when entering the tablet.
                            let pointer = self.niri.seat.get_pointer().unwrap();
                            pointer.current_location()
                        });
                        self.niri.handle_focus_follows_mouse(prev_location, &under);
                    }

                    let frame = tablet::tool::AxisFrame {
                        pressure: event.pressure_has_changed().then(|| event.pressure()),
                        distance: event.distance_has_changed().then(|| event.distance()),
                        tilt: event.tilt_has_changed().then(|| event.tilt()),
                        rotation: event.rotation_has_changed().then(|| event.rotation()),
                        slider: event.slider_has_changed().then(|| event.slider_position()),
                        wheel: event
                            .wheel_has_changed()
                            .then(|| (event.wheel_delta(), event.wheel_delta_discrete())),
                    };

                    tool.proximity_in(
                        self,
                        under.surface,
                        tablet,
                        &tablet::tool::ProximityInEvent {
                            location: pos,
                            axis: Some(frame),
                            serial,
                            time,
                        },
                    );

                    // Is proximity in usually immediately followed by other events like button? If
                    // so, then it might be worth delaying this frame() until the loop callback to
                    // batch all of them in.
                    tool.frame(self, time);

                    self.niri.pointer_visibility = PointerVisibility::Visible;
                    self.niri.tablet_cursor_location = Some(pos);
                }
                ProximityState::Out => {
                    tool.proximity_out(self, &tablet::tool::ProximityOutEvent { serial, time });
                    tool.frame(self, time);

                    // Move the mouse pointer here to avoid discontinuity.
                    //
                    // Plus, Wayland SDL2 currently warps the pointer into some weird
                    // location on proximity out, so this should help it a little.
                    if let Some(pos) = self.niri.tablet_cursor_location {
                        self.move_cursor(pos);
                    }

                    self.niri.pointer_visibility = PointerVisibility::Visible;
                    self.niri.tablet_cursor_location = None;
                }
            }

            // FIXME: granular.
            self.niri.queue_redraw_all();
        }
    }

    fn on_tablet_tool_button<I: InputBackend>(&mut self, event: I::TabletToolButtonEvent) {
        const BTN_STYLUS3: u32 = 0x149;
        const BTN_STYLUS: u32 = 0x14b;
        const BTN_STYLUS2: u32 = 0x14c;

        let tool = self.niri.seat.tablet_seat().get_tool(&event.tool());

        if let Some(tool) = tool {
            let button = event.button();
            let button_state = event.button_state();

            let mod_key = self.backend.mod_key(&self.niri.config.borrow());

            let trigger = match button {
                BTN_STYLUS => Some(Trigger::TabletStylusButton1),
                BTN_STYLUS2 => Some(Trigger::TabletStylusButton2),
                BTN_STYLUS3 => Some(Trigger::TabletStylusButton3),
                _ => None,
            };

            // Handle release binds.
            if button_state == ButtonState::Released {
                if let Some(bind) = self.niri.pending_tablet_release_binds.remove(&button) {
                    self.niri.suppressed_buttons.remove(&button);
                    self.handle_bind(bind, false, event.time());
                    return;
                }
            }

            if self.niri.suppressed_buttons.remove(&button) {
                return;
            }

            if button_state == ButtonState::Pressed {
                self.niri.cancel_interrupted_release_binds();
            }

            // Handle press binds.
            if let Some(trigger) = trigger {
                if button_state == ButtonState::Pressed {
                    let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
                    let modifiers = modifiers_from_state(mods);

                    if self.niri.screenshot_ui.is_open()
                        || self.niri.mods_with_tablet_stylus_binds.contains(&modifiers)
                    {
                        if let Some(bind) = self.find_pointer_bind(mod_key, trigger, mods) {
                            self.niri.suppressed_buttons.insert(button);
                            if should_record_release_bind(
                                &bind,
                                self.niri.is_locked(),
                                self.niri.screenshot_ui.is_open(),
                                &self.niri.bind_cooldown_timers,
                            ) {
                                self.niri
                                    .pending_tablet_release_binds
                                    .insert(button, bind.clone());
                            }
                            if bind.has_press() {
                                self.handle_bind(bind.clone(), true, event.time());
                            }
                            return;
                        }
                    }
                }
            }

            let time = event.time();

            tool.button(
                self,
                &tablet::tool::ButtonEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    button,
                    state: button_state,
                    time,
                },
            );

            tool.frame(self, time);
        }
    }

    fn on_gesture_swipe_begin<I: InputBackend>(&mut self, event: I::GestureSwipeBeginEvent) {
        self.niri.cancel_interrupted_release_binds();

        if self.niri.window_mru_ui.is_open() || self.niri.screenshot_ui.is_open() {
            // Don't start swipe gestures while in the compositor UI.
            return;
        }

        if !self.niri.is_locked() {
            if event.fingers() == 3 {
                self.niri.gesture_swipe_3f_cumulative = Some((0., 0.));

                // We handled this event.
                return;
            } else if event.fingers() == 4 {
                self.overview_entry(|state| state.niri.layout.overview_gesture_begin());
                self.niri.queue_redraw_all();

                // We handled this event.
                return;
            }
        }

        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        pointer.gesture_swipe_begin(
            self,
            &GestureSwipeBeginEvent {
                serial,
                time: event.time(),
                fingers: event.fingers(),
            },
        );
    }

    fn on_gesture_swipe_update<I: InputBackend + 'static>(
        &mut self,
        event: I::GestureSwipeUpdateEvent,
    ) where
        I::Device: 'static,
    {
        let mut delta_x = event.delta_x();
        let mut delta_y = event.delta_y();

        if let Some(libinput_event) =
            (&event as &dyn Any).downcast_ref::<input::event::gesture::GestureSwipeUpdateEvent>()
        {
            delta_x = libinput_event.dx_unaccelerated();
            delta_y = libinput_event.dy_unaccelerated();
        }

        let uninverted_delta_y = delta_y;

        let device = event.device();
        if let Some(device) = (&device as &dyn Any).downcast_ref::<input::Device>() {
            if device.config_scroll_natural_scroll_enabled() {
                delta_x = -delta_x;
                delta_y = -delta_y;
            }
        }

        let is_overview_open = self.niri.layout.is_overview_open();

        if let Some((cx, cy)) = &mut self.niri.gesture_swipe_3f_cumulative {
            *cx += delta_x;
            *cy += delta_y;

            // Check if the gesture moved far enough to decide. Threshold copied from GNOME Shell.
            let (cx, cy) = (*cx, *cy);
            if cx * cx + cy * cy >= 16. * 16. {
                self.niri.gesture_swipe_3f_cumulative = None;

                if let Some(output) = self.niri.output_under_cursor() {
                    if cx.abs() > cy.abs() {
                        let output_ws = if is_overview_open {
                            self.niri.workspace_under_cursor(true)
                        } else {
                            // We don't want to accidentally "catch" the wrong workspace during
                            // animations.
                            self.niri.output_under_cursor().and_then(|output| {
                                let mon = self.niri.layout.monitor_for_output(&output)?;
                                Some((output, mon.active_workspace_ref()))
                            })
                        };

                        if let Some((output, ws)) = output_ws {
                            let ws_idx = self.niri.layout.find_workspace_by_id(ws.id()).unwrap().0;
                            self.niri
                                .layout
                                .view_offset_gesture_begin(&output, Some(ws_idx), true);
                        }
                    } else {
                        self.niri
                            .layout
                            .workspace_switch_gesture_begin(&output, true);
                    }
                }
            }
        }

        let timestamp = Duration::from_micros(event.time().micros());

        let mut handled = false;
        let res = self
            .niri
            .layout
            .workspace_switch_gesture_update(delta_y, timestamp, true);
        if let Some(output) = res {
            if let Some(output) = output {
                self.niri.queue_redraw(&output);
            }
            handled = true;
        }

        let res = self
            .niri
            .layout
            .view_offset_gesture_update(delta_x, timestamp, true);
        if let Some(output) = res {
            if let Some(output) = output {
                self.niri.queue_redraw(&output);
            }
            handled = true;
        }

        let res = self
            .niri
            .layout
            .overview_gesture_update(-uninverted_delta_y, timestamp);
        if let Some(redraw) = res {
            if redraw {
                self.niri.queue_redraw_all();
            }
            handled = true;
        }

        if handled {
            // We handled this event.
            return;
        }

        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        pointer.gesture_swipe_update(
            self,
            &GestureSwipeUpdateEvent {
                time: event.time(),
                delta: event.delta(),
            },
        );
    }

    fn on_gesture_swipe_end<I: InputBackend>(&mut self, event: I::GestureSwipeEndEvent) {
        self.niri.gesture_swipe_3f_cumulative = None;

        let mut handled = false;
        let res = self.niri.layout.workspace_switch_gesture_end(Some(true));
        if let Some(output) = res {
            self.niri.queue_redraw(&output);
            handled = true;
        }

        let res = self.niri.layout.view_offset_gesture_end(Some(true));
        if let Some(output) = res {
            self.niri.queue_redraw(&output);
            handled = true;
        }

        let res = self.niri.layout.overview_gesture_end();
        if res {
            self.niri.queue_redraw_all();
            handled = true;
        }

        if handled {
            // We handled this event.
            return;
        }

        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        pointer.gesture_swipe_end(
            self,
            &GestureSwipeEndEvent {
                serial,
                time: event.time(),
                cancelled: event.cancelled(),
            },
        );
    }

    fn on_gesture_pinch_begin<I: InputBackend>(&mut self, event: I::GesturePinchBeginEvent) {
        self.niri.cancel_interrupted_release_binds();

        let device_id = event.device().id();

        // A begin from the device that already owns a routed sequence is part
        // of that sequence: the client never saw its begin, so it must not
        // see this one either.
        if self
            .niri
            .zoom_pinch
            .as_ref()
            .is_some_and(|routing| routing.device_id() == device_id)
        {
            return;
        }

        // A begin from another device while a sequence is routed is a
        // concurrent client gesture: it is never claimed as a second zoom
        // gesture and falls through to the normal client path.
        if self.niri.zoom_pinch.is_none() && self.can_claim_zoom_pinch(event.fingers()) {
            self.begin_zoom_pinch(device_id);
            return;
        }

        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        pointer.gesture_pinch_begin(
            self,
            &GesturePinchBeginEvent {
                serial,
                time: event.time(),
                fingers: event.fingers(),
            },
        );
    }

    fn on_gesture_pinch_update<I: InputBackend>(&mut self, event: I::GesturePinchUpdateEvent) {
        let device_id = event.device().id();

        let routing = self
            .niri
            .zoom_pinch
            .as_ref()
            .filter(|routing| routing.device_id() == device_id)
            .cloned();

        match routing {
            Some(ZoomPinchRouting::Active { output, .. }) => {
                self.update_zoom_pinch(&output, event.scale());
                return;
            }
            // The compositor owns the sequence but no longer controls the
            // zoom: the remaining events are swallowed.
            Some(ZoomPinchRouting::Swallowing { .. }) => return,
            None => {}
        }

        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        let input_sensitivity = self
            .niri
            .config
            .borrow()
            .input
            .touchpad
            .pinch_sensitivity
            .map(|x| x.0)
            .unwrap_or(1.);
        let window_sensitivity = pointer
            .current_focus()
            .map(|focused| self.niri.find_root_shell_surface(&focused))
            .and_then(|root| self.niri.layout.find_window_and_output(&root).unzip().0)
            .and_then(|window| window.rules().pinch_sensitivity)
            .unwrap_or(1.);
        let sensitivity = input_sensitivity * window_sensitivity;

        pointer.gesture_pinch_update(
            self,
            &GesturePinchUpdateEvent {
                time: event.time(),
                delta: event.delta(),
                scale: event.scale().powf(sensitivity),
                rotation: event.rotation(),
            },
        );
    }

    fn on_gesture_pinch_end<I: InputBackend>(&mut self, event: I::GesturePinchEndEvent) {
        let device_id = event.device().id();

        if self
            .niri
            .zoom_pinch
            .as_ref()
            .is_some_and(|routing| routing.device_id() == device_id)
        {
            // The physical sequence is over. A normal end and a cancelled end
            // both commit the current gesture state; a swallowed sequence
            // simply clears the routing.
            self.commit_zoom_pinch();
            return;
        }

        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        pointer.gesture_pinch_end(
            self,
            &GesturePinchEndEvent {
                serial,
                time: event.time(),
                cancelled: event.cancelled(),
            },
        );
    }

    fn on_gesture_hold_begin<I: InputBackend>(&mut self, event: I::GestureHoldBeginEvent) {
        self.niri.cancel_interrupted_release_binds();

        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        pointer.gesture_hold_begin(
            self,
            &GestureHoldBeginEvent {
                serial,
                time: event.time(),
                fingers: event.fingers(),
            },
        );
    }

    fn on_gesture_hold_end<I: InputBackend>(&mut self, event: I::GestureHoldEndEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        pointer.gesture_hold_end(
            self,
            &GestureHoldEndEvent {
                serial,
                time: event.time(),
                cancelled: event.cancelled(),
            },
        );
    }

    fn compute_absolute_display_location<I: InputBackend>(
        &self,
        evt: &impl AbsolutePositionEvent<I>,
        fallback_output: Option<&Output>,
    ) -> Option<(Output, Point<f64, Logical>)> {
        let output = evt.device().output(self);
        let output = output.filter(|output| self.niri.output_exists(output));
        let output = output.as_ref().or(fallback_output)?;
        let output_geo = self.niri.global_space.output_geometry(output).unwrap();
        let transform = output.current_transform();
        let size = transform.invert().transform_size(output_geo.size);
        let display_local =
            transform.transform_point_in(evt.position_transformed(size), &size.to_f64());
        Some((output.clone(), display_local + output_geo.loc.to_f64()))
    }

    fn compute_absolute_location<I: InputBackend>(
        &self,
        evt: &impl AbsolutePositionEvent<I>,
        fallback_output: Option<&Output>,
    ) -> Option<AbsoluteLocation> {
        if let Some((output, display)) =
            self.compute_absolute_display_location(evt, fallback_output)
        {
            return Some(self.absolute_location_from_display(display, Some(output)));
        }

        let output_geo = self.global_bounding_rectangle()?;
        let display = evt.position_transformed(output_geo.size) + output_geo.loc.to_f64();
        Some(self.absolute_location_from_display(display, None))
    }

    fn absolute_location_from_display(
        &self,
        display: Point<f64, Logical>,
        mapped_output: Option<Output>,
    ) -> AbsoluteLocation {
        let output = mapped_output.or_else(|| {
            self.niri
                .output_under(display)
                .map(|(output, _)| output.clone())
        });
        let content = output
            .as_ref()
            .map(|output| {
                let origin = self
                    .niri
                    .global_space
                    .output_geometry(output)
                    .unwrap()
                    .loc
                    .to_f64();
                let transform = self.niri.pointer_presentation_transform(output);
                Self::display_to_content(origin, display, transform)
            })
            .unwrap_or(display);

        AbsoluteLocation {
            display,
            content,
            output,
        }
    }

    /// Runs an Overview entry transition and ends the desktop zoom session.
    ///
    /// The Overview replaces the desktop presentation, so entering it is a
    /// lifecycle boundary for the desktop zoom: the zoom session is
    /// terminated rather than suppressed, and the pointer is rebased so it
    /// does not visually jump when the zoom transform disappears.
    ///
    /// `open` performs the actual Overview state transition (toggle, open,
    /// gesture begin). If it did not open the Overview — a toggle that
    /// closed it, or an open request while it is already open — the zoom
    /// session is untouched.
    fn overview_entry<R>(&mut self, open: impl FnOnce(&mut Self) -> R) -> R {
        // The pointer is displayed through the zoom presentation transform,
        // so capture its current displayed position before the transform
        // disappears; afterwards the canonical position is rebased onto it.
        let pointer = self.niri.seat.get_pointer().unwrap();
        let displayed = self
            .niri
            .display_position_for_content(pointer.current_location());
        let tablet_displayed = self
            .niri
            .tablet_cursor_location
            .map(|pos| self.niri.display_position_for_content(pos));

        // Only a real closed → open transition ends the zoom session and
        // rebases the pointer. A repeated open while the Overview is already
        // open — or while it is closing and reopens — must not reset the
        // handoff or rebase again.
        let was_open = self.niri.layout.is_overview_open();
        let result = open(self);

        if was_open || !self.niri.layout.is_overview_open() {
            return result;
        }

        trace!("ending desktop zoom session on overview entry");
        self.niri.terminate_zoom_for_overview();

        // The zoom presentation is now the identity, so the displayed
        // position is the new canonical position. The rebase is a
        // compositor-side correction, not physical motion: it goes through
        // the regular programmatic warp, which sends no relative motion.
        if let Some(displayed) = tablet_displayed {
            self.niri.tablet_cursor_location = Some(displayed);
        }
        if displayed != pointer.current_location() {
            self.move_cursor(displayed);
        }

        result
    }

    /// Toggles the Overview, ending the desktop zoom session on entry.
    pub(crate) fn toggle_overview(&mut self) {
        self.overview_entry(|state| state.niri.layout.toggle_overview());
    }

    pub(crate) fn prepare_zoom_warp_target(
        &self,
        requested: Point<f64, Logical>,
    ) -> (Point<f64, Logical>, Option<Output>) {
        let Some((output, _)) = self.niri.output_under(requested) else {
            return (requested, None);
        };

        let target = self.clamp_pointer_to_locked_viewport(requested, output);
        (target, Some(output.clone()))
    }

    fn display_to_content(
        output_origin: Point<f64, Logical>,
        display: Point<f64, Logical>,
        transform: ViewportTransform,
    ) -> Point<f64, Logical> {
        output_origin + transform.apply_inverse(display - output_origin)
    }

    /// Clamps the pointer to the viewport currently presented on `output` while
    /// the desktop zoom is locked.
    ///
    /// The viewport is derived from the pointer presentation transform, so it
    /// matches what is actually displayed: the zoomed viewport normally, and
    /// the entire output while the session is locked.
    fn clamp_pointer_to_locked_viewport(
        &self,
        pos: Point<f64, Logical>,
        output: &Output,
    ) -> Point<f64, Logical> {
        let Some(mon) = self.niri.layout.monitor_for_output(output) else {
            return pos;
        };
        let transform = self.niri.pointer_presentation_transform(output);
        if !mon.zoom().is_locked() || transform.factor() <= 1. {
            return pos;
        }

        let geom = self.niri.global_space.output_geometry(output).unwrap();
        let viewport = transform.apply_inverse_rect(Rectangle::from_size(mon.view_size()));
        let origin = geom.loc.to_f64();
        let local = pos - origin;
        origin
            + Point::from((
                local
                    .x
                    .clamp(viewport.loc.x, viewport.loc.x + viewport.size.w),
                local
                    .y
                    .clamp(viewport.loc.y, viewport.loc.y + viewport.size.h),
            ))
    }

    pub(crate) fn update_zoom_focal_for_cursor(
        &mut self,
        cursor: Point<f64, Logical>,
        output_hint: Option<&Output>,
    ) {
        let (output, cursor_local) = if let Some(output) = output_hint {
            let Some(geom) = self.niri.global_space.output_geometry(output) else {
                return;
            };
            (output.clone(), cursor - geom.loc.to_f64())
        } else {
            let Some((output, cursor_local)) = self.niri.output_under(cursor) else {
                return;
            };
            (output.clone(), cursor_local)
        };

        let session_locked = self.niri.is_locked();
        let screenshot_ui_open = self.niri.screenshot_ui.is_open();
        let region_selection_open = self.niri.region_selection.is_some();
        let mru_active = self.niri.window_mru_ui.is_active();
        let zoom_config = self.niri.config.borrow().zoom;
        if let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) {
            if !zoom_tracking_enabled(ZoomTrackingGates {
                session_locked,
                overview_active: mon.overview_active(),
                screenshot_ui_open,
                region_selection_open,
                mru_active,
            }) {
                return;
            }
            if mon.update_zoom_focal_for_cursor(cursor_local, zoom_config) {
                self.niri.queue_redraw(&output);
            }
        }
    }

    /// The canonical pointer position in `output`-local content coordinates.
    ///
    /// This is the pointer position when the pointer is on `output`, and the
    /// output center otherwise — the same fallback [`zoom_target`](Self::zoom_target)
    /// uses for its anchor. Lock state changes reanchor on this position, so
    /// callers restoring state on an output the pointer may have left must
    /// resolve it against the owning output rather than the current target.
    fn canonical_zoom_pointer(&self, output: &Output) -> Point<f64, Logical> {
        let pointer_pos = self
            .niri
            .seat
            .get_pointer()
            .map(|pointer| pointer.current_location());

        pointer_pos
            .and_then(|pos| self.niri.output_under(pos))
            .filter(|(under, _)| *under == output)
            .map(|(_, local)| local)
            .or_else(|| {
                self.niri
                    .layout
                    .monitor_for_output(output)
                    .map(|mon| mon.view_size().to_point().downscale(2.))
            })
            .unwrap_or_else(|| Point::from((0., 0.)))
    }

    /// The output a zoom action applies to, and the zoom anchor in its
    /// output-local content coordinates.
    ///
    /// The target output is the one under the canonical pointer position, or
    /// the active output when the pointer is not on any output. The anchor is
    /// the pointer position when it is on the target output, and the output
    /// center otherwise.
    ///
    /// While the Overview is active there is no desktop zoom session to
    /// target: zoom actions are ignored rather than mutating hidden state.
    fn zoom_target(&self) -> Option<(Output, Point<f64, Logical>)> {
        let pointer_pos = self
            .niri
            .seat
            .get_pointer()
            .map(|pointer| pointer.current_location());

        let pointer_output = pointer_pos.and_then(|pos| {
            self.niri
                .output_under(pos)
                .map(|(output, local)| (output.clone(), local))
        });

        let (output, anchor) = if let Some((output, anchor)) = pointer_output {
            (output, anchor)
        } else {
            let output = self.niri.layout.active_output()?.clone();
            let anchor = self.canonical_zoom_pointer(&output);
            (output, anchor)
        };

        if self
            .niri
            .layout
            .monitor_for_output(&output)
            .is_some_and(|mon| mon.overview_active())
        {
            return None;
        }

        Some((output, anchor))
    }

    /// Applies `level` to the zoom target output with an animated transition,
    /// keeping the anchor at its displayed position where the output bounds
    /// allow it.
    fn set_zoom_level(&mut self, level: f64) {
        let max_zoom = self.niri.config.borrow().zoom.max_zoom;
        let Some((output, anchor)) = self.zoom_target() else {
            return;
        };
        let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) else {
            return;
        };

        mon.zoom_to(level.clamp(1., max_zoom), anchor);
        self.niri.queue_redraw(&output);
    }

    fn zoom_by(&mut self, factor: f64) {
        let max_zoom = self.niri.config.borrow().zoom.max_zoom;
        let Some((output, anchor)) = self.zoom_target() else {
            return;
        };
        let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) else {
            return;
        };

        // Incremental actions are based on the intent level so that they stay
        // correct while zoom transitions are animated.
        let mut level = (mon.zoom().intent_level() * factor).clamp(1., max_zoom);
        if level < 1. + ZOOM_SNAP_TO_ONE_EPSILON {
            level = 1.;
        }

        if level == 1. {
            // Zooming out to the identity transform is a ToIdentity command.
            mon.zoom_to(level, anchor);
        } else if factor > 1. {
            mon.zoom_in(level, anchor);
        } else if factor < 1. {
            mon.zoom_out(level, anchor);
        }
        self.niri.queue_redraw(&output);
    }

    /// Toggles the zoom target output between 1 and `preset`.
    ///
    /// The decision is made on `intent_level` (user intent), not on the
    /// sampled animation level. With `lock` the zoom-in also locks the
    /// viewport and the toggle back to 1 unlocks it.
    fn toggle_zoom(&mut self, preset: f64, lock: bool) {
        let max_zoom = self.niri.config.borrow().zoom.max_zoom;
        let Some((output, anchor)) = self.zoom_target() else {
            return;
        };
        let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) else {
            return;
        };

        let level = if mon.zoom().intent_level() > 1. {
            1.
        } else {
            preset.clamp(1., max_zoom)
        };

        if lock && level > 1. {
            mon.zoom_to_and_lock(level, anchor);
        } else {
            mon.zoom_to(level, anchor);
        }

        if lock && level == 1. {
            // Unlock after zooming out so the restore stays centered too.
            mon.zoom_mut().set_locked(false, anchor);
        }

        self.niri.queue_redraw(&output);
    }

    /// Starts a `zoom-hold` session owned by `owner`.
    ///
    /// Snapshots the current zoom state of the target output, then animates
    /// towards `preset` (clamped to the current `max-zoom`) like a regular
    /// zoom action. If a hold is already active, it is replaced: on the same
    /// output the new session keeps the original pre-hold snapshot and simply
    /// retargets the current viewport; on another output the old session ends
    /// with an animated restore first.
    ///
    /// With `lock` the press adds a temporary locked override; release removes it.
    pub(crate) fn begin_zoom_hold(&mut self, owner: Option<Key>, preset: f64, lock: bool) {
        let max_zoom = self.niri.config.borrow().zoom.max_zoom;
        let Some((output, anchor)) = self.zoom_target() else {
            return;
        };

        // A new hold press replaces the active session (replace, not
        // nesting). On the same output the original pre-hold snapshot is
        // kept: restoring it first would produce a pointless intermediate
        // restore animation.
        if let Some(active) = self.niri.zoom_hold.as_mut() {
            if active.output == output {
                active.owner = owner;
                if lock && active.lock_base.is_none() {
                    // A plain hold retargeted by a locking hold starts
                    // restoring the lock state from this press.
                    if let Some(mon) = self.niri.layout.monitor_for_output(&output) {
                        active.lock_base = Some(
                            self.niri
                                .zoom_lock_hold
                                .as_ref()
                                .filter(|hold| hold.output == output)
                                .map_or_else(|| mon.zoom().is_locked(), |hold| hold.lock_base),
                        );
                    }
                }
            } else {
                self.end_zoom_hold_animated();
            }
        }

        let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) else {
            return;
        };

        if self.niri.zoom_hold.is_none() {
            let previous = mon.zoom().snapshot();
            let lock_base = lock.then(|| {
                self.niri
                    .zoom_lock_hold
                    .as_ref()
                    .filter(|hold| hold.output == output)
                    .map_or_else(|| mon.zoom().is_locked(), |hold| hold.lock_base)
            });
            self.niri.zoom_hold = Some(ZoomHoldState {
                owner,
                output: output.clone(),
                previous,
                lock_base,
            });
        }

        if lock {
            mon.zoom_to_and_lock(preset.clamp(1., max_zoom), anchor);
        } else {
            mon.zoom_to(preset.clamp(1., max_zoom), anchor);
        }
        self.niri.queue_redraw(&output);
    }

    /// Ends the active `zoom-hold` session with an animated restore.
    ///
    /// The viewport animates back to the saved state: the level towards the
    /// saved target and the focal point towards the saved focal. The restored
    /// levels are clamped to the current `max-zoom` and the focal to the
    /// current view size, so a config reload during the hold cannot restore
    /// an out-of-range state. A locking hold removes its temporary lock
    /// override before restoring the viewport; a surviving lock hold still
    /// applies. Plain holds leave the user lock preference untouched.
    ///
    /// This is a cleanup path, not a new user action: it is intentionally not
    /// gated on the compositor lock or the screenshot UI allow-list.
    pub(crate) fn end_zoom_hold_animated(&mut self) {
        let Some(hold) = self.niri.zoom_hold.take() else {
            return;
        };

        let pointer = self.canonical_zoom_pointer(&hold.output);
        let Some(mon) = self.niri.layout.monitor_for_output_mut(&hold.output) else {
            // The owning output is gone; there is nothing to restore.
            return;
        };

        // Resolve the remaining lock override or shared base before the zoom
        // restore: a locked restore animates only the level, so the lock must
        // already be in its final state.
        if let Some(base) = hold.lock_base {
            let locked = self
                .niri
                .zoom_lock_hold
                .as_ref()
                .filter(|active| active.output == hold.output)
                .map_or(base, |active| active.locked);
            mon.zoom_mut().set_locked(locked, pointer);
        }

        let max_zoom = self.niri.config.borrow().zoom.max_zoom;
        let mut snapshot = hold.previous;
        snapshot.level = snapshot.level.clamp(1., max_zoom);
        snapshot.target_level = snapshot.target_level.clamp(1., max_zoom);

        mon.zoom_restore(snapshot);
        self.niri.queue_redraw(&hold.output);
    }

    /// Ends the active `zoom-hold` session, restoring the saved zoom
    /// state immediately.
    ///
    /// Used by lost-release cleanup paths (VT switch, suspend, device
    /// removal, focus loss) where no frames may remain for an animated
    /// restore to complete on.
    pub(crate) fn cancel_zoom_hold_immediate(&mut self) {
        let Some(hold) = self.niri.zoom_hold.take() else {
            return;
        };

        let pointer = self.canonical_zoom_pointer(&hold.output);
        let Some(mon) = self.niri.layout.monitor_for_output_mut(&hold.output) else {
            // The owning output is gone; there is nothing to restore.
            return;
        };

        // Resolve the remaining lock override or shared base before the zoom
        // restore: a locked restore animates only the level, so the lock must
        // already be in its final state.
        if let Some(base) = hold.lock_base {
            let locked = self
                .niri
                .zoom_lock_hold
                .as_ref()
                .filter(|active| active.output == hold.output)
                .map_or(base, |active| active.locked);
            mon.zoom_mut().set_locked(locked, pointer);
        }

        let max_zoom = self.niri.config.borrow().zoom.max_zoom;
        let mut snapshot = hold.previous;
        snapshot.level = snapshot.level.clamp(1., max_zoom);
        snapshot.target_level = snapshot.target_level.clamp(1., max_zoom);

        let view_size = mon.view_size();
        mon.zoom_mut().restore_immediate(snapshot, view_size);
        self.niri.queue_redraw(&hold.output);
    }

    /// Ends the active `zoom-hold` session if it is owned by `owner`.
    ///
    /// Called on release events; a release of any other bind is a no-op.
    /// The release is a normal user action, so the restore is animated.
    pub(crate) fn end_zoom_hold_for_owner(&mut self, owner: Key) {
        if self
            .niri
            .zoom_hold
            .as_ref()
            .is_some_and(|h| h.owner == Some(owner))
        {
            self.end_zoom_hold_animated();
        }
    }

    /// Starts a momentary `zoom-lock-hold` session owned by `owner`.
    ///
    /// Inverts the lock state of the target output and captures it so the
    /// release can restore it. If a lock hold is already active, it is
    /// replaced: on the same output the new session keeps the original
    /// captured state and simply retargets the owner; on another output the
    /// old session ends first.
    pub(crate) fn begin_zoom_lock_hold(&mut self, owner: Option<Key>) {
        let Some((output, anchor)) = self.zoom_target() else {
            return;
        };

        if let Some(active) = self.niri.zoom_lock_hold.as_mut() {
            if active.output == output {
                active.owner = owner;
                return;
            }
            self.end_zoom_lock_hold();
        }

        let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) else {
            return;
        };

        let locked = !mon.zoom().is_locked();
        let lock_base = self
            .niri
            .zoom_hold
            .as_ref()
            .filter(|hold| hold.output == output)
            .and_then(|hold| hold.lock_base)
            .unwrap_or(!locked);
        mon.zoom_mut().set_locked(locked, anchor);
        self.niri.zoom_lock_hold = Some(ZoomLockHoldState {
            owner,
            output: output.clone(),
            lock_base,
            locked,
        });
        self.niri.queue_redraw(&output);
    }

    /// Ends the active lock hold, retaining a Zoom hold override or the base lock.
    ///
    /// This is a cleanup path, not a new user action: it is intentionally not
    /// gated on the compositor lock or the screenshot UI allow-list.
    pub(crate) fn end_zoom_lock_hold(&mut self) {
        let Some(hold) = self.niri.zoom_lock_hold.take() else {
            return;
        };

        let pointer = self.canonical_zoom_pointer(&hold.output);
        let Some(mon) = self.niri.layout.monitor_for_output_mut(&hold.output) else {
            // The owning output is gone; there is nothing to restore.
            return;
        };

        let locked = self
            .niri
            .zoom_hold
            .as_ref()
            .filter(|active| active.output == hold.output)
            .and_then(|active| active.lock_base)
            .map_or(hold.lock_base, |_| true);
        mon.zoom_mut().set_locked(locked, pointer);
        self.niri.queue_redraw(&hold.output);
    }

    /// Ends the active `zoom-lock-hold` session if it is owned by `owner`.
    ///
    /// Called on release events; a release of any other bind is a no-op.
    pub(crate) fn end_zoom_lock_hold_for_owner(&mut self, owner: Key) {
        if self
            .niri
            .zoom_lock_hold
            .as_ref()
            .is_some_and(|h| h.owner == Some(owner))
        {
            self.end_zoom_lock_hold();
        }
    }

    /// Closes the screenshot UI, restoring the default cursor.
    ///
    /// Closing drops the `Open` state, which also ends any active
    /// selection-move hold owned by a pressed key.
    fn close_screenshot_ui(&mut self) {
        if !self.niri.screenshot_ui.is_open() {
            return;
        }

        self.niri.screenshot_ui.close();
        self.niri
            .cursor_manager
            .set_cursor_image(CursorImageStatus::default_named());
        self.niri.queue_redraw_all();
    }

    /// Whether a pinch begin with `fingers` fingers may be claimed for the
    /// desktop zoom.
    ///
    /// The claim is decided once, at begin time: the Wayland pinch protocol
    /// requires a `begin → update* → end` sequence, so a gesture cannot be
    /// taken over or handed back mid-flight. When this returns `false` the
    /// whole sequence follows the normal client path.
    pub(crate) fn can_claim_zoom_pinch(&self, fingers: u32) -> bool {
        if self.niri.zoom_pinch.is_some() {
            return false;
        }

        let pinch_fingers = self.niri.config.borrow().zoom.pinch_fingers;
        let pointer = self.niri.seat.get_pointer().unwrap();

        // The claim is only allowed when the gesture can actually begin:
        // without a target output and its monitor (e.g. no outputs connected)
        // the begin would be swallowed and the client would receive update/end
        // events for a begin it never saw.
        let Some(mon) = self
            .zoom_target()
            .and_then(|(output, _)| self.niri.layout.monitor_for_output(&output))
        else {
            return false;
        };
        let overview_active = mon.overview_active();

        zoom_pinch_claim_allowed(ZoomPinchGates {
            pinch_fingers,
            fingers,
            session_locked: self.niri.is_locked(),
            screenshot_ui_open: self.niri.screenshot_ui.is_open(),
            mru_open: self.niri.window_mru_ui.is_open(),
            pointer_grabbed: pointer.is_grabbed(),
            overview_active,
        })
    }

    /// Claims a pinch sequence for the desktop zoom.
    ///
    /// Starts the domain gesture on the target output and records the
    /// routing state. The client does not receive the begin.
    pub(crate) fn begin_zoom_pinch(&mut self, device_id: String) {
        let Some((output, anchor)) = self.zoom_target() else {
            return;
        };
        let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) else {
            return;
        };

        trace!("claiming zoom pinch on {}", output.name());

        mon.zoom_mut().begin_gesture(anchor);
        self.niri.zoom_pinch = Some(ZoomPinchRouting::Active { output, device_id });
    }

    /// Applies a pinch update to the gesture owner output.
    ///
    /// `scale` is the cumulative scale relative to the gesture begin. If the
    /// gesture can no longer control the zoom (session lock, screenshot UI,
    /// MRU, pointer grab, Overview, owner output removal, or the zoom state
    /// was taken over by an explicit action), the current gesture is
    /// committed and the rest of the sequence is swallowed.
    pub(crate) fn update_zoom_pinch(&mut self, output: &Output, scale: f64) {
        if self.is_zoom_pinch_interrupted(output) {
            self.interrupt_zoom_pinch();
            return;
        }

        let max_zoom = self.niri.config.borrow().zoom.max_zoom;
        let Some(mon) = self.niri.layout.monitor_for_output_mut(output) else {
            return;
        };

        if mon.zoom_mut().update_gesture(scale, max_zoom) {
            self.niri.queue_redraw(output);
        }
    }

    /// Whether an `Active` zoom pinch on `output` lost its right to control
    /// the zoom.
    fn is_zoom_pinch_interrupted(&self, output: &Output) -> bool {
        let pointer = self.niri.seat.get_pointer().unwrap();

        let (overview_active, zoom_gesturing) = self
            .niri
            .layout
            .monitor_for_output(output)
            .map(|mon| (mon.overview_active(), mon.zoom().is_gesturing()))
            .unwrap_or((false, false));

        zoom_pinch_interrupted(ZoomPinchInterruption {
            session_locked: self.niri.is_locked(),
            screenshot_ui_open: self.niri.screenshot_ui.is_open(),
            mru_open: self.niri.window_mru_ui.is_open(),
            pointer_grabbed: pointer.is_grabbed(),
            overview_active,
            zoom_gesturing,
        })
    }

    /// Commits the current gesture and swallows the rest of the sequence.
    ///
    /// The client never saw the begin, so the remaining updates and the end
    /// must not reach it.
    pub(crate) fn interrupt_zoom_pinch(&mut self) {
        // Only an Active sequence can be interrupted; a Swallowing one is
        // already committed and must keep consuming events until the
        // physical end.
        if !matches!(self.niri.zoom_pinch, Some(ZoomPinchRouting::Active { .. })) {
            return;
        }

        let Some(ZoomPinchRouting::Active { output, device_id }) = self.niri.zoom_pinch.take()
        else {
            unreachable!();
        };

        trace!("interrupting zoom pinch on {}", output.name());

        if let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) {
            mon.zoom_mut().end_gesture();
        }

        self.niri.zoom_pinch = Some(ZoomPinchRouting::Swallowing { device_id });
    }

    /// Commits an `Active` gesture and clears the routing state.
    ///
    /// Used at the physical end of the sequence (normal or cancelled) and by
    /// lost-release cleanup paths (VT switch, suspend, device removal) where
    /// no more events will arrive. A `Swallowing` sequence is simply
    /// cleared.
    pub(crate) fn commit_zoom_pinch(&mut self) {
        let routing = self.niri.zoom_pinch.take();
        let Some(ZoomPinchRouting::Active { output, .. }) = routing else {
            return;
        };

        if let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) {
            mon.zoom_mut().end_gesture();
        }
    }

    /// [`commit_zoom_pinch`](Self::commit_zoom_pinch) limited to the sequence
    /// owned by `device_id`.
    ///
    /// Used on device removal: only the removed device's gesture loses its
    /// physical continuation.
    pub(crate) fn commit_zoom_pinch_for_device(&mut self, device_id: &str) {
        if self
            .niri
            .zoom_pinch
            .as_ref()
            .is_some_and(|routing| routing.device_id() == device_id)
        {
            self.commit_zoom_pinch();
        }
    }

    /// Computes the cursor position for the touch event.
    ///
    /// This function handles the touch output mapping, as well as coordinate transform
    fn compute_touch_location<I: InputBackend>(
        &self,
        evt: &impl AbsolutePositionEvent<I>,
    ) -> Option<AbsoluteLocation> {
        self.compute_absolute_location(evt, self.niri.output_for_touch())
    }

    fn on_touch_down<I: InputBackend>(&mut self, evt: I::TouchDownEvent) {
        let Some(handle) = self.niri.seat.get_touch() else {
            return;
        };
        let Some(location) = self.compute_touch_location(&evt) else {
            return;
        };
        let pos = location.content;
        let slot = evt.slot();

        self.niri.cancel_interrupted_release_binds();

        let serial = SERIAL_COUNTER.next_serial();

        let under = self.niri.contents_under(pos);

        let mod_key = self.backend.mod_key(&self.niri.config.borrow());
        let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
        let mods = modifiers_from_state(mods);
        let mod_down = mods.contains(mod_key.to_modifiers());

        if self.niri.screenshot_ui.is_open() {
            // If we'll be moving the existing selection, use the selection output.
            let output = if mod_down {
                self.niri.screenshot_ui.selection_output()
            } else {
                location.output.as_ref().or(under.output.as_ref())
            };

            if let Some(output) = output.cloned() {
                let geom = self.niri.global_space.output_geometry(&output).unwrap();
                let point = (location.display - geom.loc.to_f64())
                    .to_physical(output.current_scale().fractional_scale())
                    .to_i32_round();

                if self
                    .niri
                    .screenshot_ui
                    .pointer_down(output, point, Some(slot), mod_down)
                {
                    self.niri.queue_redraw_all();
                }
            }
        } else if let Some(mru_output) = self.niri.window_mru_ui.output() {
            if let Some((output, pos_within_output)) = self.niri.output_under(location.display) {
                if mru_output == output {
                    let id = self.niri.window_mru_ui.pointer_motion(pos_within_output);
                    if id.is_some() {
                        self.confirm_mru();
                    } else {
                        self.niri.cancel_mru();
                    }
                } else {
                    self.niri.cancel_mru();
                }
            }
        } else if !handle.is_grabbed() {
            if under.overview && !mod_down && under.output.is_some() {
                let (output, pos_within_output) = self.niri.output_under(pos).unwrap();
                let pos_within_output = self
                    .niri
                    .scene_position_within_output(output, pos_within_output);
                let output = output.clone();

                let mut matched_narrow = true;
                let mut ws = self.niri.workspace_under(false, pos);
                if ws.is_none() {
                    matched_narrow = false;
                    ws = self.niri.workspace_under(true, pos);
                }
                let ws_id = ws.map(|(_, ws)| ws.id());

                let mapped = self.niri.window_under(pos);
                let window = mapped.map(|mapped| mapped.window.clone());

                let start_data = TouchGrabStartData {
                    focus: None,
                    slot,
                    location: pos,
                };
                let start_data = AnyStartData::Touch(start_data);
                let start_timestamp = Duration::from_micros(evt.time().micros());
                let grab = TouchOverviewGrab::new(
                    start_data,
                    start_timestamp,
                    output,
                    pos_within_output,
                    ws_id,
                    matched_narrow,
                    window,
                );
                handle.set_grab(self, grab, serial);
            } else if let Some((window, _)) = under.window {
                self.niri.layout.activate_window(&window);

                // Check if we need to start a touch move grab.
                if mod_down {
                    let start_data = TouchGrabStartData {
                        focus: None,
                        slot,
                        location: pos,
                    };
                    let start_data = AnyStartData::Touch(start_data);
                    if let Some(grab) = MoveGrab::new(self, start_data, window.clone(), true, None)
                    {
                        handle.set_grab(self, grab, serial);
                    }
                }

                // FIXME: granular.
                self.niri.queue_redraw_all();
            } else if let Some(output) = under.output {
                self.niri.layout.focus_output(&output);

                // FIXME: granular.
                self.niri.queue_redraw_all();
            }
            self.niri.focus_layer_surface_if_on_demand(under.layer);
        };

        handle.down(
            self,
            under.surface,
            &DownEvent {
                slot,
                location: pos,
                serial,
                time: evt.time(),
            },
        );

        // We're using touch, hide the pointer.
        self.niri.pointer_visibility = PointerVisibility::Disabled;
    }
    fn on_touch_up<I: InputBackend>(&mut self, evt: I::TouchUpEvent) {
        let Some(handle) = self.niri.seat.get_touch() else {
            return;
        };
        let slot = evt.slot();

        if let Some(capture) = self.niri.screenshot_ui.pointer_up(Some(slot)) {
            match capture {
                EditorOutcome::Save => self.confirm_screenshot(ExportRequest::Save {
                    path: None,
                    format: None,
                    quality: None,
                }),
                EditorOutcome::Copy => self.confirm_screenshot(ExportRequest::ClipboardOnly),
                EditorOutcome::Changed => self.niri.queue_redraw_all(),
            }
        }

        let serial = SERIAL_COUNTER.next_serial();
        handle.up(
            self,
            &UpEvent {
                slot,
                serial,
                time: evt.time(),
            },
        )
    }
    fn on_touch_motion<I: InputBackend>(&mut self, evt: I::TouchMotionEvent) {
        let Some(handle) = self.niri.seat.get_touch() else {
            return;
        };
        let Some(location) = self.compute_touch_location(&evt) else {
            return;
        };
        let pos = location.content;
        let slot = evt.slot();

        if let Some(output) = self.niri.screenshot_ui.motion_output().cloned() {
            let geom = self.niri.global_space.output_geometry(&output).unwrap();
            let point = (location.display - geom.loc.to_f64())
                .to_physical(output.current_scale().fractional_scale())
                .to_i32_round::<i32>();

            self.niri.screenshot_ui.pointer_motion(point, Some(slot));
            self.niri.queue_redraw(&output);
        }

        let under = self.niri.contents_under(pos);
        handle.motion(
            self,
            under.surface,
            &TouchMotionEvent {
                slot,
                location: pos,
                time: evt.time(),
            },
        );

        // Inform the layout of an ongoing DnD operation.
        let is_dnd_grab = handle
            .with_grab(|_, grab| Self::is_dnd_grab(grab.as_any()))
            .unwrap_or(false);
        if is_dnd_grab {
            if let Some((output, pos_within_output)) = self.niri.output_under(pos) {
                let output = output.clone();
                let pos_within_output = self
                    .niri
                    .scene_position_within_output(&output, pos_within_output);
                self.niri.layout.dnd_update(output, pos_within_output);
            }
        }
    }
    fn on_touch_frame<I: InputBackend>(&mut self, _evt: I::TouchFrameEvent) {
        let Some(handle) = self.niri.seat.get_touch() else {
            return;
        };
        handle.frame(self);
    }
    fn on_touch_cancel<I: InputBackend>(&mut self, _evt: I::TouchCancelEvent) {
        if self.niri.screenshot_ui.cancel_touch() {
            self.niri.queue_redraw_all();
        }
        let Some(handle) = self.niri.seat.get_touch() else {
            return;
        };
        handle.cancel(self);
    }

    fn on_switch_toggle<I: InputBackend>(&mut self, evt: I::SwitchToggleEvent) {
        let Some(switch) = evt.switch() else {
            return;
        };

        if switch == Switch::Lid {
            let is_closed = evt.state() == SwitchState::On;
            trace!("lid switch {}", if is_closed { "closed" } else { "opened" });
            self.set_lid_closed(is_closed);
        }

        let action = {
            let bindings = &self.niri.config.borrow().switch_events;
            find_configured_switch_action(bindings, switch, evt.state())
        };

        if let Some(action) = action {
            self.do_action(action, true, evt.time());
        }
    }

    pub fn is_dnd_grab(grab: &dyn Any) -> bool {
        // Normal DnD
        grab.is::<DnDGrab<Self, WlDataSource, WlSurface>>()
            // Null-source DnD: weston-dnd --self-only
            || grab.is::<DnDGrab<Self, WlSurface, WlSurface>>()
    }

    fn grab_can_be_cancelled_with_esc(grab: &(dyn PointerGrab<State> + 'static)) -> bool {
        let grab = grab.as_any();
        grab.is::<PickWindowGrab>()
            || grab.is::<PickColorGrab>()
            || grab.is::<region_selection::RegionSelectionGrab>()
            || Self::is_dnd_grab(grab)
    }

    /// Updates focus according to the focus-on-type-in-overview layer rule.
    ///
    /// `keysym` is the modified keysym that just got pressed.
    ///
    /// Returns `true` if some surface got focused.
    fn handle_focus_on_type_in_overview(&mut self, keysym: Option<Keysym>) -> bool {
        /// Checks whether the key should trigger focus-on-type.
        ///
        /// This check notably excludes Compose and dead keys:
        ///
        /// - They are normally handled by the IME, and an IME cannot work with this focus-on-type
        ///   implementation since it requires the surface to be focused.
        /// - Among toolkits that can handle them without an IME, GTK has that disabled by default,
        ///   and Qt has a bug where it drops the first Compose or dead key (the one that arrives
        ///   right after wl_keyboard.enter).
        /// - Dead keys are a bit annoying to check for as there's not a ready-made function for
        ///   that in xkb.
        /// - This only concerns the very first typed key, and it is very unlikely that the user
        ///   wants to start their type to search with a dead key.
        fn is_typed_keysym(keysym: Keysym) -> bool {
            keysym.key_char().is_some_and(|c| !c.is_ascii_control())
        }

        if !self.niri.keyboard_focus.is_overview() {
            return false;
        }

        if !keysym.is_some_and(is_typed_keysym) {
            return false;
        }

        // Find the surface to focus.
        //
        // The focus is on the overview, so we know there are no exclusive or grabbing
        // layer surfaces.
        let Some(surface) = self.niri.layout.active_output().and_then(|output| {
            let layers = layer_map_for_output(output);

            // The order matches how update_keyboard_focus() generally works.
            let overlay = layers.layers_on(Layer::Overlay).rev();
            let top = layers.layers_on(Layer::Top).rev();
            let surface = overlay.chain(top).find(|surface| {
                if surface.cached_state().keyboard_interactivity
                    != wlr_layer::KeyboardInteractivity::OnDemand
                {
                    return false;
                }

                self.niri
                    .mapped_layer_surfaces
                    .get(surface)
                    .is_some_and(|mapped| mapped.rules().focus_on_type_in_overview)
            });
            surface.cloned()
        }) else {
            return false;
        };

        self.niri.layer_shell_on_demand_focus = Some(surface);
        true
    }
}

/// The environment gates that decide whether the zoom camera may track the
/// pointer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ZoomTrackingGates {
    pub session_locked: bool,
    /// Whether the target output's Overview is active.
    pub overview_active: bool,
    pub screenshot_ui_open: bool,
    pub region_selection_open: bool,
    /// Whether the recent-windows UI is visually active (open or closing).
    pub mru_active: bool,
}

/// Whether cursor movement may drive the desktop zoom focal point.
///
/// Tracking is suspended while the session is locked (the lock surface is a
/// replacement presentation, so pointer motion must not move the hidden zoom
/// camera), while the Overview is active, and while the screenshot UI or the
/// recent-windows UI is visually active, or during region selection.
pub(crate) fn zoom_tracking_enabled(gates: ZoomTrackingGates) -> bool {
    !gates.session_locked
        && !gates.overview_active
        && !gates.screenshot_ui_open
        && !gates.region_selection_open
        && !gates.mru_active
}

/// The environment gates a pinch begin must pass to be claimed for the
/// desktop zoom.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ZoomPinchGates {
    /// The configured `zoom.pinch-fingers`, `None` when pinch zoom is off.
    pub pinch_fingers: Option<u32>,
    /// The finger count of the begin event.
    pub fingers: u32,
    pub session_locked: bool,
    pub screenshot_ui_open: bool,
    pub mru_open: bool,
    /// Whether the pointer is in a non-default grab (move, resize, DnD,
    /// pick, …).
    pub pointer_grabbed: bool,
    /// Whether the target output's Overview is active.
    pub overview_active: bool,
}

/// Whether a pinch begin may be claimed for the desktop zoom.
///
/// Every gate must pass: the configured finger count must match, no
/// replacement UI may be open, the pointer must not be grabbed, and the
/// target output must not be in the Overview.
pub(crate) fn zoom_pinch_claim_allowed(gates: ZoomPinchGates) -> bool {
    gates.pinch_fingers == Some(gates.fingers)
        && !gates.session_locked
        && !gates.screenshot_ui_open
        && !gates.mru_open
        && !gates.pointer_grabbed
        && !gates.overview_active
}

/// The environment conditions that interrupt a claimed zoom pinch.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ZoomPinchInterruption {
    pub session_locked: bool,
    pub screenshot_ui_open: bool,
    pub mru_open: bool,
    /// Whether the pointer is in a non-default grab.
    pub pointer_grabbed: bool,
    /// Whether the owner output's Overview is active.
    pub overview_active: bool,
    /// Whether the owner output's zoom state is still `Gesturing`.
    pub zoom_gesturing: bool,
}

/// Whether a claimed zoom pinch lost its right to control the zoom.
///
/// The owner output being gone is reported by the caller as
/// `zoom_gesturing: false`; every other condition is a replacement
/// presentation or an explicit zoom action taking over the transition.
pub(crate) fn zoom_pinch_interrupted(interruption: ZoomPinchInterruption) -> bool {
    interruption.session_locked
        || interruption.screenshot_ui_open
        || interruption.mru_open
        || interruption.pointer_grabbed
        || interruption.overview_active
        || !interruption.zoom_gesturing
}

impl Niri {
    fn cancel_interrupted_release_binds(&mut self) {
        retain_press_binds(&mut self.pending_release_binds);
        retain_press_binds(&mut self.pending_mouse_release_binds);
        retain_press_binds(&mut self.pending_tablet_release_binds);
    }

    /// Returns output and workspace index for a workspace reference.
    ///
    /// The output is `None` if it matches the active output (because in this case, no cross-output
    /// movement is necessary).
    ///
    /// Returns `None` if the reference doesn't match any workspace.
    fn resolve_workspace_reference(
        &self,
        reference: WorkspaceReference,
    ) -> Option<(Option<Output>, usize)> {
        let (mut output, index) = self.find_output_and_workspace_index(reference)?;
        if let Some(active) = self.layout.active_output() {
            if output.as_ref() == Some(active) {
                // No cross-output window movement is necessary.
                output = None;
            }
        }

        Some((output, index))
    }
}

fn retain_press_binds<K>(binds: &mut HashMap<K, Bind>) {
    binds.retain(|_, bind| bind.has_press());
}

fn released_key_intercept_result(
    suppressed_keys: &mut HashSet<Keycode>,
    pending_release_binds: &mut HashMap<Keycode, Bind>,
    key_code: Keycode,
) -> ShouldInterceptResult {
    let bind = pending_release_binds.remove(&key_code);
    let suppressed = suppressed_keys.remove(&key_code);

    bind_intercept_result(bind, !suppressed)
}

fn bind_intercept_result(bind: Option<Bind>, forward: bool) -> ShouldInterceptResult {
    match (bind, forward) {
        (Some(bind), true) => ShouldInterceptResult::ForwardAndHandle(bind),
        (Some(bind), false) => ShouldInterceptResult::InterceptAndHandle(bind),
        (None, true) => ShouldInterceptResult::Forward,
        (None, false) => ShouldInterceptResult::InterceptOnly,
    }
}

fn is_bind_on_cooldown(bind: &Bind, cooldown_timers: &HashMap<Key, RegistrationToken>) -> bool {
    bind.cooldown.is_some() && cooldown_timers.contains_key(&bind.key)
}

/// Checks whether the key should be intercepted, and tracks the presses of intercepted keys.
///
/// An intercepted key press is recorded in `suppressed_keys`, which prevents its release from
/// being forwarded to clients. If the matching bind has a release action, the bind is also
/// recorded in `pending_release_binds`, so that its release action triggers when the key is
/// released, regardless of the modifiers held at that point.
///
/// A release action only triggers if the bind's modifiers matched when the key was pressed.
///
/// A release-only bind is cancelled by other input before this runs; see
/// `cancel_interrupted_release_binds()`. A bind with a press action always runs its release action.
///
/// A bind with `pass-through` still runs its actions, but also forwards the presses and releases to
/// clients.
///
/// A bind whose press action is rate-limited by its cooldown is skipped entirely:
/// No action runs, and no release action is recorded.
fn should_intercept_key<'a>(
    suppressed_keys: &mut HashSet<Keycode>,
    pending_release_binds: &mut HashMap<Keycode, Bind>,
    cooldown_timers: &HashMap<Key, RegistrationToken>,
    bindings: impl Iterator<Item = &'a Bind> + Clone,
    mod_key: ModKey,
    key_code: Keycode,
    modified: Option<Keysym>,
    raw: &[Keysym],
    pressed: bool,
    mods: Modifiers,
    disable_power_key_handling: bool,
    is_inhibiting_shortcuts: bool,
    is_locked: bool,
    is_in_screenshot: bool,
) -> ShouldInterceptResult {
    // A release never runs a press action, so its result depends only on the bind recorded when
    // the key was pressed, and on whether that press was suppressed.
    if !pressed {
        return released_key_intercept_result(suppressed_keys, pending_release_binds, key_code);
    }

    let bind = find_bind(
        bindings,
        mod_key,
        modified,
        raw,
        mods,
        disable_power_key_handling,
    );
    // If we don't have a bind, forward the key.
    let Some(bind) = bind else {
        return ShouldInterceptResult::Forward;
    };

    // When inhibiting shortcuts, forward the key.
    if is_inhibiting_shortcuts && bind.allow_inhibiting {
        return ShouldInterceptResult::Forward;
    }

    // If the bind is not allowed when locked, forward the key.
    //
    // This early return is not necessary to prevent the action from running because
    // allow_when_locked is also checked in handle_bind() (this is required for key repeat).
    // However, especially with the GlobalShortcuts portal, it's quite easy to bind single letter
    // keys. This forward lets them work to type on the lock screen so the user isn't locked out.
    if is_locked && !bind_allowed_when_locked(&bind, true) {
        return ShouldInterceptResult::Forward;
    }

    // By default we intercept the key which hides both the press and release from clients.
    // Clients still learn about the modifier state via `advertise_modifier_state()`.
    //
    // Release-only binds are not intercepted by default so that bindings like `Ctrl+Alt`
    // do not break application shortcuts.
    let forward = bind.pass_through.unwrap_or(!bind.has_press());
    if !forward {
        suppressed_keys.insert(key_code);
    }

    if should_record_release_bind(&bind, is_locked, is_in_screenshot, cooldown_timers) {
        pending_release_binds.insert(key_code, bind.clone());
    }

    // We need to check cooldown here matching the check in should_record_release_bind() above.
    // Otherwise, a bind on cooldown would start repeat, which would then trigger its press action
    // without recording the corresponding release action.
    //
    // Another (arguably more correct) way would be to ensure a pending release bind when running
    // key repeat. If that's implemented, this condition can be simplified.
    let run_press_action = bind.has_press() && !is_bind_on_cooldown(&bind, cooldown_timers);

    bind_intercept_result(run_press_action.then_some(bind), forward)
}

fn find_bind<'a, I: Iterator<Item = &'a Bind> + Clone>(
    bindings: I,
    mod_key: ModKey,
    modified: Option<Keysym>,
    raw: &[Keysym],
    mods: Modifiers,
    disable_power_key_handling: bool,
) -> Option<Bind> {
    let _span = tracy_client::span!("find_bind");

    use keysyms::*;

    // Handle hardcoded binds.
    #[allow(non_upper_case_globals)] // wat
    let hardcoded_action = match modified.map_or(KEY_NoSymbol, Keysym::raw) {
        modified @ KEY_XF86Switch_VT_1..=KEY_XF86Switch_VT_12 => {
            let vt = (modified - KEY_XF86Switch_VT_1 + 1) as u8;
            Some(Action::ChangeVt(vt))
        }
        KEY_XF86PowerOff if !disable_power_key_handling => Some(Action::PowerKeySuspend),
        _ => None,
    };

    if let Some(action) = hardcoded_action {
        return Some(Bind {
            key: Key {
                // Not entirely correct but it doesn't matter in how we currently use it.
                trigger: Trigger::Keysym(modified.unwrap()),
                modifiers: Modifiers::empty(),
            },
            action: BoundAction::Press(action),
            // Repeating VT switches and power off doesn't make sense (and it actually happens on
            // FreeBSD where it doesn't get released and ends up broken).
            repeat: false,
            pass_through: None,
            cooldown: None,
            allow_when_locked: false,
            // In a worst-case scenario, the user has no way to unlock the compositor and a
            // misbehaving client has a keyboard shortcuts inhibitor, "jailing" the user.
            // The user must always be able to change VTs to recover from such a situation.
            // It also makes no sense to inhibit the default power key handling.
            // Hardcoded binds must never be inhibited.
            allow_inhibiting: false,
            hotkey_overlay_title: None,
        });
    }

    // A modifier key can trigger binds bound as the compositor mod key (`Mod`), by its own keysym
    // (like `Alt_L`), or as the modifier itself (like `Alt`). Return the first bind that matches.
    let find = |mut bindings: I, key: Keysym| {
        bindings
            .find(|bind| {
                let bind_trigger = bind.key.trigger;
                // Check that the bind modifiers match the held modifiers.
                //
                // Pass the bind's trigger itself since we'll check the trigger match below.
                // (Note that this means mod_key is not properly checked when it matches the
                // trigger.)
                if !bind_matches_trigger(bind, bind_trigger, mod_key, mods) {
                    return false;
                }

                // Binds that consist only of generic modifiers can be hit in any order (trigger key
                // does not have to be the last). This is consistent with how these types of binds
                // work elsewhere.
                //
                // For example:
                // - Alt + Shift to switch keyboard layout on Windows
                // - Ctrl + Alt to show inlay hints in VSCode
                if bind_trigger.is_generic_modifier() {
                    // Bind trigger matching compositor mod isn't properly checked above.
                    // Check it here.
                    if (bind_trigger == Trigger::CompositorMod
                        || bind_trigger == Trigger::Modifier(mod_key))
                        && !mods.contains(mod_key.to_modifiers())
                    {
                        return false;
                    }

                    // Check that the key we pressed is one of the bind modifiers.
                    let mut raw_mods = Trigger::Keysym(key).implied_modifier();
                    if mod_key.matches_keysym(key) {
                        raw_mods |= Modifiers::COMPOSITOR;
                    }
                    return !raw_mods.is_empty() && bind.key.modifiers.intersects(raw_mods);
                }

                // Modifier-only binds can be written in several ways:
                // - `Mod { quit; }` - Trigger::CompositorMod
                // - `Super { quit; }` - Trigger::Modifier(_)
                // - `Super_L { quit; }` - Trigger::Keysym(_)
                //
                // These only matter for keyboard keys and not for mouse or others. So, check them
                // here.
                trigger_matches_keysym(bind_trigger, key, mod_key)
            })
            .cloned()
    };

    let mut keys = modified.into_iter().chain(raw.iter().copied());
    keys.find_map(|key| find(bindings.clone(), key))
}

fn trigger_matches_keysym(trigger: Trigger, key: Keysym, mod_key: ModKey) -> bool {
    match trigger {
        Trigger::CompositorMod => mod_key.matches_keysym(key),
        Trigger::Keysym(keysym) => keysym == key,
        Trigger::Modifier(modifier) => modifier.matches_keysym(key),
        _ => false,
    }
}

/// Finds the configured bind for a trigger and held modifiers.
///
/// Returns the first bind with this exact trigger whose modifiers match, so overlapping binds
/// like `Mod+Q` and `Super+Q` are resolved by definition order.
fn find_configured_bind<'a>(
    bindings: impl IntoIterator<Item = &'a Bind, IntoIter = impl Iterator<Item = &'a Bind> + Clone>,
    mod_key: ModKey,
    trigger: Trigger,
    mods: ModifiersState,
) -> Option<Bind> {
    let modifiers = modifiers_from_state(mods);

    bindings
        .into_iter()
        .find(|bind| bind_matches_trigger(bind, trigger, mod_key, modifiers))
        .cloned()
}

fn bind_matches_trigger(bind: &Bind, trigger: Trigger, mod_key: ModKey, mods: Modifiers) -> bool {
    if bind.key.trigger != trigger {
        return false;
    }

    let mut held_modifiers = mods;
    let mut required_modifiers = bind.key.modifiers;

    // Check if the trigger is the mod key itself, either as `Mod`, as its own keysym (like
    // `Super_L`), or as the modifier itself (like `Super`). If so, normalize the modifiers not
    // to need it.
    let trigger_is_mod_key = match trigger {
        Trigger::CompositorMod => true,
        Trigger::Modifier(modifier) => modifier == mod_key,
        Trigger::Keysym(keysym) => mod_key.matches_keysym(keysym),
        _ => false,
    };

    if trigger_is_mod_key {
        held_modifiers.remove(mod_key.to_modifiers());
        required_modifiers.remove(Modifiers::COMPOSITOR | mod_key.to_modifiers());
    } else {
        if held_modifiers.contains(mod_key.to_modifiers()) {
            held_modifiers |= Modifiers::COMPOSITOR;
        }
        if required_modifiers.contains(Modifiers::COMPOSITOR) {
            required_modifiers |= mod_key.to_modifiers();
        } else if required_modifiers.contains(mod_key.to_modifiers()) {
            required_modifiers |= Modifiers::COMPOSITOR;
        }
    }

    required_modifiers == held_modifiers
}

fn find_configured_switch_action(
    bindings: &SwitchBinds,
    switch: Switch,
    state: SwitchState,
) -> Option<Action> {
    let switch_action = match (switch, state) {
        (Switch::Lid, SwitchState::Off) => &bindings.lid_open,
        (Switch::Lid, SwitchState::On) => &bindings.lid_close,
        (Switch::TabletMode, SwitchState::Off) => &bindings.tablet_mode_off,
        (Switch::TabletMode, SwitchState::On) => &bindings.tablet_mode_on,
        _ => unreachable!(),
    };
    switch_action
        .as_ref()
        .map(|switch_action| Action::Spawn(switch_action.spawn.clone()))
}

fn modifiers_from_state(mods: ModifiersState) -> Modifiers {
    let mut modifiers = Modifiers::empty();
    if mods.ctrl {
        modifiers |= Modifiers::CTRL;
    }
    if mods.shift {
        modifiers |= Modifiers::SHIFT;
    }
    if mods.alt {
        modifiers |= Modifiers::ALT;
    }
    if mods.logo {
        modifiers |= Modifiers::SUPER;
    }
    if mods.iso_level3_shift {
        modifiers |= Modifiers::ISO_LEVEL3_SHIFT;
    }
    if mods.iso_level5_shift {
        modifiers |= Modifiers::ISO_LEVEL5_SHIFT;
    }
    modifiers
}

fn should_activate_monitors<I: InputBackend>(event: &InputEvent<I>) -> bool {
    match event {
        InputEvent::Keyboard { event } if event.state() == KeyState::Pressed => true,
        InputEvent::PointerButton { event } if event.state() == ButtonState::Pressed => true,
        InputEvent::PointerMotion { .. }
        | InputEvent::PointerMotionAbsolute { .. }
        | InputEvent::PointerAxis { .. }
        | InputEvent::GestureSwipeBegin { .. }
        | InputEvent::GesturePinchBegin { .. }
        | InputEvent::GestureHoldBegin { .. }
        | InputEvent::TouchDown { .. }
        | InputEvent::TouchMotion { .. }
        | InputEvent::TabletToolAxis { .. }
        | InputEvent::TabletToolProximity { .. }
        | InputEvent::TabletToolTip { .. }
        | InputEvent::TabletToolButton { .. } => true,
        // Ignore events like device additions and removals, key releases, gesture ends.
        _ => false,
    }
}

fn should_hide_hotkey_overlay<I: InputBackend>(event: &InputEvent<I>) -> bool {
    match event {
        InputEvent::Keyboard { event } if event.state() == KeyState::Pressed => true,
        InputEvent::PointerButton { event } if event.state() == ButtonState::Pressed => true,
        InputEvent::PointerAxis { .. }
        | InputEvent::GestureSwipeBegin { .. }
        | InputEvent::GesturePinchBegin { .. }
        | InputEvent::TouchDown { .. }
        | InputEvent::TouchMotion { .. }
        | InputEvent::TabletToolTip { .. }
        | InputEvent::TabletToolButton { .. } => true,
        _ => false,
    }
}

fn should_hide_exit_confirm_dialog<I: InputBackend>(event: &InputEvent<I>) -> bool {
    match event {
        InputEvent::Keyboard { event } if event.state() == KeyState::Pressed => true,
        InputEvent::PointerButton { event } if event.state() == ButtonState::Pressed => true,
        InputEvent::PointerAxis { .. }
        | InputEvent::GestureSwipeBegin { .. }
        | InputEvent::GesturePinchBegin { .. }
        | InputEvent::TouchDown { .. }
        | InputEvent::TouchMotion { .. }
        | InputEvent::TabletToolTip { .. }
        | InputEvent::TabletToolButton { .. } => true,
        _ => false,
    }
}

fn should_notify_activity<I: InputBackend>(event: &InputEvent<I>) -> bool {
    !matches!(
        event,
        InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }
    )
}

fn should_reset_pointer_inactivity_timer<I: InputBackend>(event: &InputEvent<I>) -> bool {
    matches!(
        event,
        InputEvent::PointerAxis { .. }
            | InputEvent::PointerButton { .. }
            | InputEvent::PointerMotion { .. }
            | InputEvent::PointerMotionAbsolute { .. }
            | InputEvent::TabletToolAxis { .. }
            | InputEvent::TabletToolButton { .. }
            | InputEvent::TabletToolProximity { .. }
            | InputEvent::TabletToolTip { .. }
    )
}

fn allowed_when_locked(action: &Action) -> bool {
    matches!(
        action,
        Action::ChangeVt(_)
            | Action::Suspend
            | Action::PowerKeySuspend
            | Action::PowerOffMonitors
            | Action::PowerOnMonitors
            | Action::SwitchLayout(_)
            | Action::ToggleKeyboardShortcutsInhibit
            | Action::ToggleTouchpad
    )
}

fn bind_allowed_when_locked(bind: &Bind, pressed: bool) -> bool {
    if bind.allow_when_locked {
        return true;
    }

    match &bind.action {
        BoundAction::Press(action) | BoundAction::Release(action) => allowed_when_locked(action),
        BoundAction::Both { press, release } => {
            if pressed {
                allowed_when_locked(press) && allowed_when_locked(release)
            } else {
                // The press ran, so the release must run too.
                true
            }
        }
    }
}

fn should_record_release_bind(
    bind: &Bind,
    is_locked: bool,
    is_in_screenshot: bool,
    cooldown_timers: &HashMap<Key, RegistrationToken>,
) -> bool {
    if bind.has_press() && is_bind_on_cooldown(bind, cooldown_timers) {
        return false;
    }

    bind.has_release()
        && (!is_locked || bind_allowed_when_locked(bind, true))
        && (!is_in_screenshot || bind_allowed_during_screenshot(bind, true))
}

fn is_screenshot_editor_action(action: &Action) -> bool {
    matches!(
        action,
        Action::ScreenshotTool { .. }
            | Action::ScreenshotTogglePalette
            | Action::ScreenshotSetPalette { .. }
            | Action::ScreenshotPaletteColor { .. }
            | Action::ScreenshotBrushColor { .. }
            | Action::ScreenshotContext { .. }
            | Action::ScreenshotArrowColor { .. }
            | Action::ScreenshotRectangleColor { .. }
            | Action::ScreenshotUndo
            | Action::ScreenshotRedo
            | Action::ScreenshotTogglePointer
            | Action::ScreenshotSetPointer { .. }
            | Action::ScreenshotToggleAxes
            | Action::ScreenshotAxesHold
            | Action::ScreenshotAxesHoldRelease
            | Action::ScreenshotSetAxes { .. }
            | Action::ScreenshotMoveSelection { .. }
            | Action::ScreenshotResizeSelection { .. }
            | Action::ScreenshotMoveSelectionHold
            | Action::ScreenshotMoveSelectionHoldRelease
            | Action::ScreenshotMagnifierZoom { .. }
            | Action::ScreenshotFocusNext
            | Action::ScreenshotFocusPrevious
            | Action::ScreenshotConfirm
            | Action::ScreenshotCancel
            | Action::ConfirmScreenshot { .. }
            | Action::CancelScreenshot
    )
}

fn allowed_during_screenshot(action: &Action) -> bool {
    matches!(
        action,
        Action::Quit(_)
            | Action::ChangeVt(_)
            | Action::Suspend
            | Action::PowerKeySuspend
            | Action::PowerOffMonitors
            | Action::PowerOnMonitors
            | Action::ToggleTouchpad
            // Intended for binds such as volume up/down, lock the screen, etc.
            | Action::Spawn(_)
            | Action::SpawnSh(_)
            // The screenshot UI can handle these.
            | Action::MoveColumnLeft(_)
            | Action::MoveColumnLeftOrToMonitorLeft
            | Action::MoveColumnRight(_)
            | Action::MoveColumnRightOrToMonitorRight
            | Action::MoveWindowUp(_)
            | Action::MoveWindowUpOrToWorkspaceUp
            | Action::MoveWindowDown(_)
            | Action::MoveWindowDownOrToWorkspaceDown
            | Action::MoveColumnToMonitorLeft
            | Action::MoveColumnToMonitorRight
            | Action::MoveColumnToMonitorUp
            | Action::MoveColumnToMonitorDown
            | Action::MoveColumnToMonitorPrevious
            | Action::MoveColumnToMonitorNext
            | Action::MoveColumnToMonitor(_)
            | Action::MoveWindowToMonitorLeft
            | Action::MoveWindowToMonitorRight
            | Action::MoveWindowToMonitorUp
            | Action::MoveWindowToMonitorDown
            | Action::MoveWindowToMonitorPrevious
            | Action::MoveWindowToMonitorNext
            | Action::MoveWindowToMonitor(_)
            | Action::SetWindowWidth(_)
            | Action::SetWindowHeight(_)
            | Action::SetColumnWidth(_)
            // Screenshot UI's own actions.
            | Action::CancelScreenshot
            | Action::ConfirmScreenshot { .. }
            | Action::ScreenshotTogglePointer
            | Action::ScreenshotTool { .. }
            | Action::ScreenshotTogglePalette
            | Action::ScreenshotSetPalette { .. }
            | Action::ScreenshotPaletteColor { .. }
            | Action::ScreenshotBrushColor { .. }
            | Action::ScreenshotContext { .. }
            | Action::ScreenshotArrowColor { .. }
            | Action::ScreenshotRectangleColor { .. }
            | Action::ScreenshotUndo
            | Action::ScreenshotRedo
            | Action::ScreenshotSetPointer { .. }
            | Action::ScreenshotToggleAxes
            | Action::ScreenshotAxesHold
            | Action::ScreenshotAxesHoldRelease
            | Action::ScreenshotSetAxes { .. }
            | Action::ScreenshotMoveSelection { .. }
            | Action::ScreenshotResizeSelection { .. }
            | Action::ScreenshotMoveSelectionHold
            | Action::ScreenshotMoveSelectionHoldRelease
            | Action::ScreenshotMagnifierZoom { .. }
            | Action::ScreenshotFocusNext
            | Action::ScreenshotFocusPrevious
            | Action::ScreenshotConfirm
            | Action::ScreenshotCancel
    )
}

fn bind_allowed_during_screenshot(bind: &Bind, pressed: bool) -> bool {
    match &bind.action {
        BoundAction::Press(action) | BoundAction::Release(action) => {
            allowed_during_screenshot(action)
        }
        BoundAction::Both { press, release } => {
            if pressed {
                allowed_during_screenshot(press) && allowed_during_screenshot(release)
            } else {
                // The press ran, so the release must run too.
                true
            }
        }
    }
}

pub fn apply_libinput_settings(
    config: &niri_config::Input,
    device: &mut input::Device,
    touchpad_disabled_by_toggle: bool,
) {
    // According to Mutter code, this setting is specific to touchpads.
    let is_touchpad = device.config_tap_finger_count() > 0;
    if is_touchpad {
        let c = &config.touchpad;
        let is_off = c.off || touchpad_disabled_by_toggle;
        let _ = device.config_send_events_set_mode(if is_off {
            input::SendEventsMode::DISABLED
        } else if c.disabled_on_external_mouse {
            input::SendEventsMode::DISABLED_ON_EXTERNAL_MOUSE
        } else {
            input::SendEventsMode::ENABLED
        });
        let _ = device.config_tap_set_enabled(c.tap);
        let _ = device.config_dwt_set_enabled(c.dwt);
        let _ = device.config_dwtp_set_enabled(c.dwtp);
        let _ = device.config_tap_set_drag_lock_enabled(if c.drag_lock {
            input::DragLockState::EnabledTimeout
        } else {
            input::DragLockState::Disabled
        });
        let _ = device.config_scroll_set_natural_scroll_enabled(c.natural_scroll);
        let _ = device.config_accel_set_speed(c.accel_speed.0);
        let _ = device.config_left_handed_set(c.left_handed);
        let _ = device.config_middle_emulation_set_enabled(c.middle_emulation);

        if let Some(drag) = c.drag {
            let _ = device.config_tap_set_drag_enabled(drag);
        } else {
            let default = device.config_tap_default_drag_enabled();
            let _ = device.config_tap_set_drag_enabled(default);
        }

        if let Some(accel_profile) = c.accel_profile {
            let _ = device.config_accel_set_profile(accel_profile.into());
        } else if let Some(default) = device.config_accel_default_profile() {
            let _ = device.config_accel_set_profile(default);
        }

        if let Some(method) = c.scroll_method {
            let _ = device.config_scroll_set_method(method.into());

            if method == niri_config::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        } else if let Some(default) = device.config_scroll_default_method() {
            let _ = device.config_scroll_set_method(default);

            if default == input::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        }

        if let Some(tap_button_map) = c.tap_button_map {
            let _ = device.config_tap_set_button_map(tap_button_map.into());
        } else if let Some(default) = device.config_tap_default_button_map() {
            let _ = device.config_tap_set_button_map(default);
        }

        if let Some(method) = c.click_method {
            let _ = device.config_click_set_method(method.into());
        } else if let Some(default) = device.config_click_default_method() {
            let _ = device.config_click_set_method(default);
        }
    }

    // This is how Mutter tells apart mice.
    let mut is_trackball = false;
    let mut is_trackpoint = false;
    if let Some(udev_device) = unsafe { device.udev_device() } {
        if udev_device.property_value("ID_INPUT_TRACKBALL").is_some() {
            is_trackball = true;
        }
        if udev_device
            .property_value("ID_INPUT_POINTINGSTICK")
            .is_some()
        {
            is_trackpoint = true;
        }
    }

    let is_mouse = device.has_capability(input::DeviceCapability::Pointer)
        && !is_touchpad
        && !is_trackball
        && !is_trackpoint;
    if is_mouse {
        let c = &config.mouse;
        let _ = device.config_send_events_set_mode(if c.off {
            input::SendEventsMode::DISABLED
        } else {
            input::SendEventsMode::ENABLED
        });
        let _ = device.config_scroll_set_natural_scroll_enabled(c.natural_scroll);
        let _ = device.config_accel_set_speed(c.accel_speed.0);
        let _ = device.config_left_handed_set(c.left_handed);
        let _ = device.config_middle_emulation_set_enabled(c.middle_emulation);

        if let Some(accel_profile) = c.accel_profile {
            let _ = device.config_accel_set_profile(accel_profile.into());
        } else if let Some(default) = device.config_accel_default_profile() {
            let _ = device.config_accel_set_profile(default);
        }

        if let Some(method) = c.scroll_method {
            let _ = device.config_scroll_set_method(method.into());

            if method == niri_config::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        } else if let Some(default) = device.config_scroll_default_method() {
            let _ = device.config_scroll_set_method(default);

            if default == input::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        }
    }

    if is_trackball {
        let c = &config.trackball;
        let _ = device.config_send_events_set_mode(if c.off {
            input::SendEventsMode::DISABLED
        } else {
            input::SendEventsMode::ENABLED
        });
        let _ = device.config_scroll_set_natural_scroll_enabled(c.natural_scroll);
        let _ = device.config_accel_set_speed(c.accel_speed.0);
        let _ = device.config_middle_emulation_set_enabled(c.middle_emulation);
        let _ = device.config_left_handed_set(c.left_handed);

        if let Some(accel_profile) = c.accel_profile {
            let _ = device.config_accel_set_profile(accel_profile.into());
        } else if let Some(default) = device.config_accel_default_profile() {
            let _ = device.config_accel_set_profile(default);
        }

        if let Some(method) = c.scroll_method {
            let _ = device.config_scroll_set_method(method.into());

            if method == niri_config::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        } else if let Some(default) = device.config_scroll_default_method() {
            let _ = device.config_scroll_set_method(default);

            if default == input::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        }
    }

    if is_trackpoint {
        let c = &config.trackpoint;
        let _ = device.config_send_events_set_mode(if c.off {
            input::SendEventsMode::DISABLED
        } else {
            input::SendEventsMode::ENABLED
        });
        let _ = device.config_scroll_set_natural_scroll_enabled(c.natural_scroll);
        let _ = device.config_accel_set_speed(c.accel_speed.0);
        let _ = device.config_left_handed_set(c.left_handed);
        let _ = device.config_middle_emulation_set_enabled(c.middle_emulation);

        if let Some(accel_profile) = c.accel_profile {
            let _ = device.config_accel_set_profile(accel_profile.into());
        } else if let Some(default) = device.config_accel_default_profile() {
            let _ = device.config_accel_set_profile(default);
        }

        if let Some(method) = c.scroll_method {
            let _ = device.config_scroll_set_method(method.into());

            if method == niri_config::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        } else if let Some(default) = device.config_scroll_default_method() {
            let _ = device.config_scroll_set_method(default);

            if default == input::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        }
    }

    let is_tablet = device.has_capability(input::DeviceCapability::TabletTool);
    if is_tablet {
        let c = &config.tablet;
        let _ = device.config_send_events_set_mode(if c.off {
            input::SendEventsMode::DISABLED
        } else {
            input::SendEventsMode::ENABLED
        });

        #[rustfmt::skip]
        const IDENTITY_MATRIX: [f32; 6] = [
            1., 0., 0.,
            0., 1., 0.,
        ];

        let _ = device.config_calibration_set_matrix(
            c.calibration_matrix
                .as_deref()
                .and_then(|m| m.try_into().ok())
                .or(device.config_calibration_default_matrix())
                .unwrap_or(IDENTITY_MATRIX),
        );

        let _ = device.config_left_handed_set(c.left_handed);
    }

    let is_touch = device.has_capability(input::DeviceCapability::Touch);
    if is_touch {
        let c = &config.touch;
        let _ = device.config_send_events_set_mode(if c.off {
            input::SendEventsMode::DISABLED
        } else {
            input::SendEventsMode::ENABLED
        });

        #[rustfmt::skip]
        const IDENTITY_MATRIX: [f32; 6] = [
            1., 0., 0.,
            0., 1., 0.,
        ];

        let _ = device.config_calibration_set_matrix(
            c.calibration_matrix
                .as_deref()
                .and_then(|m| m.try_into().ok())
                .or(device.config_calibration_default_matrix())
                .unwrap_or(IDENTITY_MATRIX),
        );
    }
}

pub fn mods_with_binds(mod_key: ModKey, binds: &Binds, triggers: &[Trigger]) -> HashSet<Modifiers> {
    let mut rv = HashSet::new();
    for bind in &binds.0 {
        if !triggers.contains(&bind.key.trigger) {
            continue;
        }

        let mut mods = bind.key.modifiers;
        if mods.contains(Modifiers::COMPOSITOR) {
            mods.remove(Modifiers::COMPOSITOR);
            mods.insert(mod_key.to_modifiers());
        }

        rv.insert(mods);
    }

    rv
}

pub fn mods_with_mouse_binds(mod_key: ModKey, binds: &Binds) -> HashSet<Modifiers> {
    mods_with_binds(
        mod_key,
        binds,
        &[
            Trigger::MouseLeft,
            Trigger::MouseRight,
            Trigger::MouseMiddle,
            Trigger::MouseBack,
            Trigger::MouseForward,
        ],
    )
}

pub fn mods_with_horizontal_wheel_binds(mod_key: ModKey, binds: &Binds) -> HashSet<Modifiers> {
    mods_with_binds(
        mod_key,
        binds,
        &[Trigger::WheelScrollLeft, Trigger::WheelScrollRight],
    )
}

pub fn mods_with_vertical_wheel_binds(mod_key: ModKey, binds: &Binds) -> HashSet<Modifiers> {
    mods_with_binds(
        mod_key,
        binds,
        &[Trigger::WheelScrollUp, Trigger::WheelScrollDown],
    )
}

pub fn mods_with_finger_scroll_binds(mod_key: ModKey, binds: &Binds) -> HashSet<Modifiers> {
    mods_with_binds(
        mod_key,
        binds,
        &[
            Trigger::TouchpadScrollUp,
            Trigger::TouchpadScrollDown,
            Trigger::TouchpadScrollLeft,
            Trigger::TouchpadScrollRight,
        ],
    )
}

pub fn mods_with_tablet_stylus_binds(mod_key: ModKey, binds: &Binds) -> HashSet<Modifiers> {
    mods_with_binds(
        mod_key,
        binds,
        &[
            Trigger::TabletStylusButton1,
            Trigger::TabletStylusButton2,
            Trigger::TabletStylusButton3,
        ],
    )
}

fn grab_allows_hot_corner(grab: &(dyn PointerGrab<State> + 'static)) -> bool {
    let grab = grab.as_any();

    // We lean on the blocklist approach here since it's not a terribly big deal if hot corner
    // works where it shouldn't, but it could prevent some workflows if the hot corner doesn't work
    // when it should.
    //
    // Some notable grabs not mentioned here:
    // - DnDGrab allows hot corner to DnD across workspaces.
    // - ClickGrab keeps pointer focus on the window, so the hot corner doesn't trigger.
    // - Touch grabs: touch doesn't trigger the hot corner.
    if grab.is::<ResizeGrab>() || grab.is::<SpatialMovementGrab>() {
        return false;
    }

    if let Some(grab) = grab.downcast_ref::<MoveGrab>() {
        // Window move allows hot corner to DnD across workspaces.
        if !grab.is_move() {
            return false;
        }
    }

    true
}

fn hardcoded_overview_binds<'a>() -> impl Iterator<Item = &'a Bind> + Clone {
    const fn bind(key: Keysym, action: Action, repeat: bool) -> Bind {
        Bind {
            key: Key {
                trigger: Trigger::Keysym(key),
                modifiers: Modifiers::empty(),
            },
            action: BoundAction::Press(action),
            repeat,
            pass_through: None,
            cooldown: None,
            allow_when_locked: false,
            allow_inhibiting: false,
            hotkey_overlay_title: None,
        }
    }

    const BINDS: &[Bind] = &[
        bind(Keysym::Escape, Action::ToggleOverview, false),
        bind(Keysym::Return, Action::ToggleOverview, false),
        bind(Keysym::Left, Action::FocusColumnLeft, true),
        bind(Keysym::Right, Action::FocusColumnRight, true),
        bind(Keysym::Up, Action::FocusWindowOrWorkspaceUp, true),
        bind(Keysym::Down, Action::FocusWindowOrWorkspaceDown, true),
    ];

    BINDS.iter()
}

/// Returns an iterator over bindings.
///
/// Includes dynamically populated bindings like the MRU UI.
fn make_binds_iter<'a>(
    config: &'a Config,
    screenshot_ui: &'a ScreenshotUi,
    mru: &'a mut WindowMruUi,
    hotkeys: &'a XxHotkeyManagerState,
    #[cfg(feature = "dbus")] global_shortcuts: &'a GlobalShortcutsPortalBinds,
    overview_focused: bool,
    mods: Modifiers,
) -> impl Iterator<Item = &'a Bind> + Clone {
    let general_binds = config.binds.0.iter();

    // Figure out the binds to use depending on whether the MRU is enabled and/or open.
    let general_binds = (!mru.is_open()).then_some(general_binds);
    let general_binds = general_binds.into_iter().flatten();

    let mru_binds =
        (config.recent_windows.on || mru.is_open()).then_some(config.recent_windows.binds.iter());
    let mru_binds = mru_binds.into_iter().flatten();

    let mru_open_binds = mru.is_open().then(|| mru.opened_bindings(mods));
    let mru_open_binds = mru_open_binds.into_iter().flatten();

    // Configured screenshot editor binds are only active while the UI is open.
    // Bare Space is suppressed while dragging a selection so it moves the origin instead.
    let suppress_space = screenshot_ui.suppresses_space_bind();
    let screenshot_binds = screenshot_ui
        .is_open()
        .then(|| {
            config.screenshot.binds.iter().filter(move |bind| {
                !(suppress_space
                    && bind.key.trigger == Trigger::Keysym(Keysym::space)
                    && bind.key.modifiers.is_empty())
            })
        })
        .into_iter()
        .flatten();

    let overview_binds = overview_focused
        .then(hardcoded_overview_binds)
        .into_iter()
        .flatten();

    // The precedence is screenshot UI, then general, then MRU binds.
    let all_binds = screenshot_binds
        .chain(general_binds)
        .chain(mru_binds)
        .chain(mru_open_binds)
        .chain(overview_binds);

    // Binds requested by clients go last: the GlobalShortcuts portal, then xx-hotkey.
    // GlobalShortcuts is prioritized as it has a higher visibility and consent from the user.
    #[cfg(feature = "dbus")]
    let all_binds = all_binds.chain(global_shortcuts.binds());
    let all_binds = all_binds.chain(hotkeys.binds());

    all_binds
}

/// Returns whether the config has a bind that takes precedence over a client bind with this key.
pub fn has_bind_shadowing_xx_hotkey(
    config: &Config,
    #[cfg(feature = "dbus")] global_shortcuts: &GlobalShortcutsPortalBinds,
    mod_key: ModKey,
    key: Key,
) -> bool {
    let recent_windows = &config.recent_windows;
    let mru_binds = recent_windows.on.then_some(recent_windows.binds.iter());
    let binds = config.binds.0.iter().chain(mru_binds.into_iter().flatten());

    #[cfg(feature = "dbus")]
    let binds = binds.chain(global_shortcuts.binds());

    let mut binds = binds;

    match key.trigger {
        Trigger::Keysym(keysym) => find_bind(
            binds,
            mod_key,
            Some(keysym),
            &[],
            key.modifiers,
            config.input.disable_power_key_handling,
        )
        .is_some(),
        trigger => binds.any(|bind| bind_matches_trigger(bind, trigger, mod_key, key.modifiers)),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    use smithay::output::{Mode, PhysicalProperties, Scale, Subpixel};
    use smithay::utils::Size;

    use super::*;
    use crate::animation::{Animation, Clock};
    use crate::ui::screenshot_editor::Editor;
    use crate::ui::screenshot_ui::Interaction;

    const CLOSE_KEYSYM: Keysym = Keysym::q;
    const CLOSE_KEY_CODE: Keycode = Keycode::new(CLOSE_KEYSYM.raw());
    struct TestState {
        disable_power_key_handling: bool,
        is_inhibiting: bool,
        is_locked: bool,
        is_in_screenshot: bool,
        suppressed_keys: HashSet<Keycode>,
        pending_release_binds: HashMap<Keycode, Bind>,
        cooldown_timers: HashMap<Key, RegistrationToken>,
    }

    fn create_test_state() -> TestState {
        TestState {
            disable_power_key_handling: false,
            is_inhibiting: false,
            is_locked: false,
            is_in_screenshot: false,
            suppressed_keys: HashSet::new(),
            pending_release_binds: HashMap::new(),
            cooldown_timers: HashMap::new(),
        }
    }

    /// Returns a bind with the given trigger, modifiers, and action, and default flags.
    fn bind(trigger: Trigger, modifiers: Modifiers, action: BoundAction) -> Bind {
        Bind {
            key: Key { trigger, modifiers },
            action,
            repeat: false,
            pass_through: None,
            cooldown: None,
            allow_when_locked: false,
            allow_inhibiting: true,
            hotkey_overlay_title: None,
        }
    }

    /// Returns a `Mod+Q` bind with the given action and default flags.
    fn close_bind(action: BoundAction) -> Bind {
        bind(Trigger::Keysym(CLOSE_KEYSYM), Modifiers::COMPOSITOR, action)
    }

    /// Processes a press of the `Mod+Q` bind that the tests are written with.
    fn press_close_key(
        state: &mut TestState,
        bindings: &Binds,
        mods: Modifiers,
    ) -> ShouldInterceptResult {
        process_close_key(state, bindings, mods, KeyState::Pressed)
    }

    /// Processes a release of the `Mod+Q` bind that the tests are written with.
    fn release_close_key(
        state: &mut TestState,
        bindings: &Binds,
        mods: Modifiers,
    ) -> ShouldInterceptResult {
        process_close_key(state, bindings, mods, KeyState::Released)
    }

    fn process_close_key(
        state: &mut TestState,
        bindings: &Binds,
        mods: Modifiers,
        key_state: KeyState,
    ) -> ShouldInterceptResult {
        let pressed = key_state == KeyState::Pressed;

        if pressed {
            retain_press_binds(&mut state.pending_release_binds);
        }

        should_intercept_key(
            &mut state.suppressed_keys,
            &mut state.pending_release_binds,
            &state.cooldown_timers,
            bindings.0.iter(),
            ModKey::Super,
            CLOSE_KEY_CODE,
            Some(CLOSE_KEYSYM),
            &[],
            pressed,
            mods,
            state.disable_power_key_handling,
            state.is_inhibiting,
            state.is_locked,
            state.is_in_screenshot,
        )
    }

    macro_rules! assert_matches {
        ($expression:expr, $pattern:pat) => {
            let value = $expression;
            assert!(
                matches!(value, $pattern),
                "Expected {:?} to match {}",
                value,
                stringify!($pattern)
            );
        };
    }

    #[test]
    fn comp_mod_handling() {
        let bindings = Binds(vec![
            bind(
                Trigger::Keysym(Keysym::q),
                Modifiers::COMPOSITOR,
                BoundAction::Press(Action::CloseWindow),
            ),
            bind(
                Trigger::Keysym(Keysym::h),
                Modifiers::SUPER,
                BoundAction::Press(Action::FocusColumnLeft),
            ),
            bind(
                Trigger::Keysym(Keysym::j),
                Modifiers::empty(),
                BoundAction::Press(Action::FocusWindowDown),
            ),
            bind(
                Trigger::Keysym(Keysym::k),
                Modifiers::COMPOSITOR | Modifiers::SUPER,
                BoundAction::Press(Action::FocusWindowUp),
            ),
            bind(
                Trigger::Keysym(Keysym::l),
                Modifiers::SUPER | Modifiers::ALT,
                BoundAction::Press(Action::FocusColumnRight),
            ),
            bind(
                Trigger::Keysym(Keysym::Super_L),
                Modifiers::empty(),
                BoundAction::Release(Action::ToggleOverview),
            ),
        ]);

        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::q),
                ModifiersState {
                    logo: true,
                    ..Default::default()
                },
            )
            .as_ref(),
            Some(&bindings.0[0])
        );
        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::q),
                ModifiersState::default(),
            ),
            None,
        );

        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::h),
                ModifiersState {
                    logo: true,
                    ..Default::default()
                },
            )
            .as_ref(),
            Some(&bindings.0[1])
        );
        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::h),
                ModifiersState::default(),
            ),
            None,
        );

        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::j),
                ModifiersState {
                    logo: true,
                    ..Default::default()
                },
            ),
            None,
        );
        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::j),
                ModifiersState::default(),
            )
            .as_ref(),
            Some(&bindings.0[2])
        );

        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::k),
                ModifiersState {
                    logo: true,
                    ..Default::default()
                },
            )
            .as_ref(),
            Some(&bindings.0[3])
        );
        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::k),
                ModifiersState::default(),
            ),
            None,
        );

        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::l),
                ModifiersState {
                    logo: true,
                    alt: true,
                    ..Default::default()
                },
            )
            .as_ref(),
            Some(&bindings.0[4])
        );
        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::l),
                ModifiersState {
                    logo: true,
                    ..Default::default()
                },
            ),
            None,
        );

        // A release-only bind is found the same as any other: what to do with it depends on the
        // event, not on the lookup.
        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::Super_L),
                ModifiersState::default(),
            )
            .as_ref(),
            Some(&bindings.0[5])
        );
    }

    #[test]
    fn bind_allowed_when_locked_requires_both_actions_of_a_both_bind() {
        // A press could start something that its release would never undo, so both actions must be
        // allowed while locked.
        let both = |press, release| close_bind(BoundAction::Both { press, release });
        assert!(!bind_allowed_when_locked(
            &both(Action::Suspend, Action::CloseWindow),
            true
        ));
        assert!(!bind_allowed_when_locked(
            &both(Action::CloseWindow, Action::Suspend),
            true
        ));
        assert!(bind_allowed_when_locked(
            &both(Action::Suspend, Action::PowerOffMonitors),
            true
        ));
    }

    #[test]
    fn bind_allowed_when_locked_requires_only_the_single_action() {
        assert!(bind_allowed_when_locked(
            &close_bind(BoundAction::Press(Action::Suspend)),
            true
        ));
        assert!(!bind_allowed_when_locked(
            &close_bind(BoundAction::Press(Action::CloseWindow)),
            true
        ));
        assert!(bind_allowed_when_locked(
            &close_bind(BoundAction::Release(Action::Suspend)),
            false
        ));
        assert!(!bind_allowed_when_locked(
            &close_bind(BoundAction::Release(Action::CloseWindow)),
            false
        ));
    }

    #[test]
    fn bind_allowed_when_locked_always_allows_a_both_bind_release() {
        // The release only happens if its press ran, and the press required both actions to be
        // allowed, so the release is never blocked separately.
        let both = close_bind(BoundAction::Both {
            press: Action::Suspend,
            release: Action::CloseWindow,
        });
        assert!(bind_allowed_when_locked(&both, false));
    }

    #[test]
    fn allow_when_locked_allows_the_whole_bind() {
        let bind = |action| Bind {
            allow_when_locked: true,
            ..close_bind(action)
        };
        assert!(bind_allowed_when_locked(
            &bind(BoundAction::Press(Action::CloseWindow)),
            true
        ));
        assert!(bind_allowed_when_locked(
            &bind(BoundAction::Release(Action::CloseWindow)),
            false
        ));

        let both = bind(BoundAction::Both {
            press: Action::CloseWindow,
            release: Action::CenterColumn,
        });
        assert!(bind_allowed_when_locked(&both, true));
        assert!(bind_allowed_when_locked(&both, false));
    }

    #[test]
    fn locked_both_bind_does_not_run_its_press_when_its_release_is_not_allowed() {
        // `Mod+Q { press { suspend; } release { close-window; } }`: the press is allowed while
        // locked but the release isn't, so the press must not run, since nothing could undo it.
        let bindings = Binds(vec![close_bind(BoundAction::Both {
            press: Action::Suspend,
            release: Action::CloseWindow,
        })]);

        let mut state = TestState {
            is_locked: true,
            ..create_test_state()
        };
        let result = press_close_key(&mut state, &bindings, Modifiers::SUPER);

        // `handle_bind()` drops the press while locked, and nothing is recorded to undo.
        assert_matches!(result, ShouldInterceptResult::Forward);
        assert!(state.pending_release_binds.is_empty());

        let result = release_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(result, ShouldInterceptResult::Forward);
    }

    #[test]
    fn both_bind_release_recorded_while_unlocked_runs_while_locked() {
        // Its press action ran while unlocked, so the release must run later even if the screen got
        // locked in between.
        let bindings = Binds(vec![close_bind(BoundAction::Both {
            press: Action::Suspend,
            release: Action::CloseWindow,
        })]);

        let mut state = create_test_state();
        let result = press_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(result, ShouldInterceptResult::InterceptAndHandle(_));
        assert!(state.pending_release_binds.contains_key(&CLOSE_KEY_CODE));

        state.is_locked = true;
        let result = release_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(
            result,
            ShouldInterceptResult::InterceptAndHandle(Bind {
                action: BoundAction::Both {
                    release: Action::CloseWindow,
                    ..
                },
                ..
            })
        );
        assert!(state.pending_release_binds.is_empty());
    }

    #[test]
    fn release_only_bind_is_recorded_on_press_and_runs_on_release() {
        let bindings = Binds(vec![close_bind(BoundAction::Release(Action::CloseWindow))]);

        let mut state = create_test_state();
        let result = press_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(result, ShouldInterceptResult::Forward);
        assert!(state.pending_release_binds.contains_key(&CLOSE_KEY_CODE));

        let result = release_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(
            result,
            ShouldInterceptResult::ForwardAndHandle(Bind {
                action: BoundAction::Release(Action::CloseWindow),
                ..
            })
        );
        assert!(state.pending_release_binds.is_empty());
    }

    #[test]
    fn release_only_bind_allowed_while_locked_is_recorded_and_runs_while_locked() {
        let bindings = Binds(vec![Bind {
            allow_when_locked: true,
            ..close_bind(BoundAction::Release(Action::CloseWindow))
        }]);

        let mut state = TestState {
            is_locked: true,
            ..create_test_state()
        };
        let result = press_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(result, ShouldInterceptResult::Forward);
        assert!(state.pending_release_binds.contains_key(&CLOSE_KEY_CODE));

        let result = release_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(
            result,
            ShouldInterceptResult::ForwardAndHandle(Bind {
                action: BoundAction::Release(Action::CloseWindow),
                ..
            })
        );
        assert!(state.pending_release_binds.is_empty());
    }

    #[test]
    fn release_only_bind_not_allowed_while_locked_is_not_recorded_while_locked() {
        let bindings = Binds(vec![close_bind(BoundAction::Release(Action::CloseWindow))]);

        let mut state = TestState {
            is_locked: true,
            ..create_test_state()
        };
        let result = press_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(result, ShouldInterceptResult::Forward);
        assert!(state.pending_release_binds.is_empty());

        let result = release_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(result, ShouldInterceptResult::Forward);
        assert!(state.pending_release_binds.is_empty());
    }

    #[test]
    fn bind_allowed_during_screenshot_requires_both_actions_of_a_both_bind() {
        // A press could start something that its release would never undo, so both actions must be
        // allowed while the screenshot UI is open.
        let both = |press, release| close_bind(BoundAction::Both { press, release });
        assert!(!bind_allowed_during_screenshot(
            &both(Action::MoveColumnLeft(true), Action::CloseWindow),
            true
        ));
        assert!(!bind_allowed_during_screenshot(
            &both(Action::CloseWindow, Action::MoveColumnLeft(true)),
            true
        ));
        assert!(bind_allowed_during_screenshot(
            &both(Action::MoveColumnLeft(true), Action::MoveWindowUp(true)),
            true
        ));
    }

    #[test]
    fn bind_allowed_during_screenshot_requires_only_the_single_action() {
        assert!(bind_allowed_during_screenshot(
            &close_bind(BoundAction::Press(Action::MoveColumnLeft(true))),
            true
        ));
        assert!(!bind_allowed_during_screenshot(
            &close_bind(BoundAction::Press(Action::CloseWindow)),
            true
        ));
    }

    #[test]
    fn bind_allowed_during_screenshot_always_allows_a_both_bind_release() {
        // The release only happens if its press ran, so the screenshot UI opening in between must
        // not block it.
        let both = |press, release| close_bind(BoundAction::Both { press, release });
        assert!(bind_allowed_during_screenshot(
            &both(Action::MoveColumnLeft(true), Action::CloseWindow),
            false
        ));
        assert!(bind_allowed_during_screenshot(
            &both(Action::CloseWindow, Action::MoveColumnLeft(true)),
            false
        ));

        // A release-only bind has no press to undo, so its own action must be allowed.
        assert!(bind_allowed_during_screenshot(
            &close_bind(BoundAction::Release(Action::MoveColumnLeft(true))),
            false
        ));
        assert!(!bind_allowed_during_screenshot(
            &close_bind(BoundAction::Release(Action::CloseWindow)),
            false
        ));
    }
    #[test]
    fn display_to_content_identity_preserves_global_origin() {
        let origin = Point::from((1920., 100.));
        let display = Point::from((2075., 325.));

        assert_eq!(
            State::display_to_content(origin, display, ViewportTransform::identity()),
            display
        );
    }

    #[test]
    fn display_to_content_inverts_zoom_after_localizing() {
        let origin = Point::from((1920., 100.));
        let transform = ViewportTransform::new(Point::from((100., 100.)), 2.);
        let content = Point::from((2020., 300.));
        let display = origin + transform.apply(content - origin);

        assert_eq!(
            State::display_to_content(origin, display, transform),
            content
        );
    }

    /// A `ScreenshotUi` in the `Open` state without rendering resources. Only
    /// used to drive the key-binding paths, which never touch render state.
    fn open_screenshot_ui() -> ScreenshotUi {
        let clock = Clock::default();
        let config = Rc::new(RefCell::new(Config::default()));
        let output = Output::new(
            "test".to_string(),
            PhysicalProperties {
                size: Size::from((0, 0)),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        );
        output.change_current_state(
            Some(Mode {
                size: Size::from((1920, 1080)),
                refresh: 60000,
            }),
            None,
            Some(Scale::Fractional(1.)),
            None,
        );
        let animation = config.borrow().animations.screenshot_ui_open.0;
        ScreenshotUi::Open {
            selection: (output, Point::from((0, 0)), Point::from((1919, 1079))),
            output_data: HashMap::new(),
            interaction: Interaction::Idle,
            editor: Editor::default(),
            show_pointer: true,
            send_notification: true,
            open_anim: Animation::new(clock.clone(), 0., 1., 0., animation),
            clock,
            config,
            path: None,
            pending_config: false,
            mod_key: ModKey::Super,
            hold_key: None,
            axes: Default::default(),
        }
    }

    fn intercept_key(
        suppressed_keys: &mut HashSet<Keycode>,
        pending_release_binds: &mut HashMap<Keycode, Bind>,
        cooldown_timers: &HashMap<Key, RegistrationToken>,
        bindings: &[Bind],
        keysym: Keysym,
        mods: Modifiers,
        pressed: bool,
        is_in_screenshot: bool,
    ) -> ShouldInterceptResult {
        should_intercept_key(
            suppressed_keys,
            pending_release_binds,
            cooldown_timers,
            bindings.iter(),
            ModKey::Super,
            // The keycode is arbitrary; only the keysym and modifiers matter.
            Keycode::from(keysym.raw() + 8),
            Some(keysym),
            &[keysym],
            pressed,
            mods,
            false,
            false,
            false,
            is_in_screenshot,
        )
    }

    #[test]
    fn screenshot_editor_binds_in_make_binds_iter() {
        let mut config = Config::default();
        config.binds.0 = vec![bind(
            Trigger::Keysym(Keysym::q),
            Modifiers::CTRL,
            BoundAction::Press(Action::CloseWindow),
        )];
        config.screenshot.binds = vec![bind(
            Trigger::Keysym(Keysym::z),
            Modifiers::CTRL,
            BoundAction::Press(Action::ScreenshotUndo),
        )];
        let closed_ui = ScreenshotUi::new(Clock::default(), Default::default());
        let mut mru = WindowMruUi::new(Default::default());
        let display =
            smithay::reexports::wayland_server::Display::<State>::new().unwrap();
        let hotkeys =
            XxHotkeyManagerState::new::<State, _>(&display.handle(), |_| true);
        #[cfg(feature = "dbus")]
        let global_shortcuts = GlobalShortcutsPortalBinds::new();

        let closed: Vec<_> = make_binds_iter(
            &config,
            &closed_ui,
            &mut mru,
            &hotkeys,
            #[cfg(feature = "dbus")]
            &global_shortcuts,
            false,
            Modifiers::empty(),
        )
        .collect();
        assert!(closed
            .iter()
            .all(|b| b.press_action() != Some(&Action::ScreenshotUndo)));
        assert!(closed
            .iter()
            .any(|b| b.press_action() == Some(&Action::CloseWindow)));

        let open_ui = open_screenshot_ui();
        let open: Vec<_> = make_binds_iter(
            &config,
            &open_ui,
            &mut mru,
            &hotkeys,
            #[cfg(feature = "dbus")]
            &global_shortcuts,
            false,
            Modifiers::empty(),
        )
        .collect();
        assert!(open
            .iter()
            .any(|b| b.press_action() == Some(&Action::ScreenshotUndo)));
    }

    #[test]
    fn screenshot_editor_binds_allow_list_and_release_after_closing() {
        let mut suppressed = HashSet::new();
        let mut pending = HashMap::new();
        let cooldowns = HashMap::new();
        let mut undo = bind(
            Trigger::Keysym(Keysym::z),
            Modifiers::CTRL,
            BoundAction::Press(Action::ScreenshotUndo),
        );
        undo.repeat = false;
        let binds = [
            bind(
                Trigger::Keysym(Keysym::z),
                Modifiers::CTRL,
                BoundAction::Press(Action::CloseWindow),
            ),
            undo,
        ];

        // While open, editor bind runs and intercepts press + release.
        let mut screenshot_ui = open_screenshot_ui();
        let press = intercept_key(
            &mut suppressed,
            &mut pending,
            &cooldowns,
            &binds[1..],
            Keysym::z,
            Modifiers::CTRL,
            true,
            screenshot_ui.is_open(),
        );
        assert!(matches!(
            press,
            ShouldInterceptResult::InterceptAndHandle(Bind {
                action: BoundAction::Press(Action::ScreenshotUndo),
                repeat: false,
                ..
            })
        ));
        screenshot_ui.close();
        let release = intercept_key(
            &mut suppressed,
            &mut pending,
            &cooldowns,
            &binds[1..],
            Keysym::z,
            Modifiers::CTRL,
            false,
            screenshot_ui.is_open(),
        );
        assert!(matches!(release, ShouldInterceptResult::InterceptOnly));
        assert!(suppressed.is_empty());

        // Ordinary binds remain allowed during screenshot if listed (e.g. Spawn).
        let volume = [bind(
            Trigger::Keysym(Keysym::z),
            Modifiers::CTRL,
            BoundAction::Press(Action::Spawn(vec!["volume".into()])),
        )];
        let press = intercept_key(
            &mut suppressed,
            &mut pending,
            &cooldowns,
            &volume,
            Keysym::z,
            Modifiers::CTRL,
            true,
            true,
        );
        assert!(matches!(
            press,
            ShouldInterceptResult::InterceptAndHandle(Bind {
                action: BoundAction::Press(Action::Spawn(_)),
                ..
            })
        ));
    }

    #[test]
    fn modifier_key_as_trigger_matches_own_press() {
        // `Shift_L` parses with its implied `SHIFT` modifier, matching the state
        // reported by XKB after the key is depressed.
        let mut suppressed_keys = HashSet::new();
        let mut pending = HashMap::new();
        let cooldowns = HashMap::new();
        let binds = [bind(
            Trigger::Keysym(Keysym::Shift_L),
            Modifiers::SHIFT,
            BoundAction::Press(Action::ScreenshotToggleAxes),
        )];

        let press = intercept_key(
            &mut suppressed_keys,
            &mut pending,
            &cooldowns,
            &binds,
            Keysym::Shift_L,
            Modifiers::SHIFT,
            true,
            true,
        );
        assert!(matches!(
            press,
            ShouldInterceptResult::InterceptAndHandle(Bind {
                action: BoundAction::Press(Action::ScreenshotToggleAxes),
                ..
            })
        ));
        assert!(suppressed_keys.contains(&Keycode::from(Keysym::Shift_L.raw() + 8)));

        // Releasing the key after other modifiers are up still suppresses.
        let release = intercept_key(
            &mut suppressed_keys,
            &mut pending,
            &cooldowns,
            &binds,
            Keysym::Shift_L,
            Modifiers::empty(),
            false,
            true,
        );
        assert!(matches!(release, ShouldInterceptResult::InterceptOnly));
        assert!(suppressed_keys.is_empty());

        // The bind does not fire with extra modifiers held.
        let press = intercept_key(
            &mut suppressed_keys,
            &mut pending,
            &cooldowns,
            &binds,
            Keysym::Shift_L,
            Modifiers::SHIFT | Modifiers::CTRL,
            true,
            true,
        );
        assert!(matches!(press, ShouldInterceptResult::Forward));
        assert!(suppressed_keys.is_empty());
    }
}
