use std::time::Instant;

use anyhow::Context;
use tokio::sync::mpsc::{self};
use tracing::warn;
use uuid::Uuid;
use wm_common::{BindingModeConfig, HideCorner, WindowState, WmEvent};
use wm_platform::{
  Direction, Dispatcher, Display, NativeWindow, Point, Rect,
};
#[cfg(target_os = "windows")]
use wm_platform::{NativeWindowWindowsExt, OpacityValue};

use crate::{
  commands::{
    container::set_focused_descendant,
    general::platform_sync,
    monitor::{add_monitor, move_bounded_workspaces_to_new_monitor},
    window::{
      check_is_manageable, manage_window_with_properties,
      move_window_to_workspace, unmanage_window,
    },
    workspace::{activate_workspace, deactivate_workspace},
  },
  models::{
    Container, Monitor, NativeMonitorProperties, NativeWindowProperties,
    RootContainer, WindowContainer, Workspace, WorkspaceTarget,
  },
  pending_sync::PendingSync,
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  window_state::{self, WindowWorkspaceMap},
};

pub struct WmState {
  /// Root node of the container tree. Monitors are the children of the
  /// root node, followed by workspaces, then split containers/windows.
  pub root_container: RootContainer,

  pub dispatcher: Dispatcher,

  pub pending_sync: PendingSync,

  /// Name of the most recently focused workspace.
  ///
  /// Used for the `general.toggle_workspace_on_refocus` option on
  /// workspace focus.
  pub recent_workspace_name: Option<String>,

  /// The previously focused window that had focus effects applied.
  ///
  /// Used to efficiently update window effects by only removing focus
  /// effects from the previous window rather than all windows when focus
  /// changes.
  pub prev_effects_window: Option<WindowContainer>,

  /// Time since a previously focused window was unmanaged or minimized.
  ///
  /// Used to decide whether to override incoming focus events.
  pub unmanaged_or_minimized_timestamp: Option<Instant>,

  /// Configs of currently enabled binding modes.
  pub binding_modes: Vec<BindingModeConfig>,

  /// Windows that the WM should ignore. Windows can be added via the
  /// `ignore` command.
  pub ignored_windows: Vec<NativeWindow>,

  /// Whether the WM is paused.
  pub is_paused: bool,

  /// Whether the OS focused window is the same as the WM focused window.
  pub is_focus_synced: bool,

  /// Whether the initial state has been populated.
  has_initialized: bool,

  /// Last window-to-workspace mapping persisted to disk. Used to avoid
  /// redundant writes when window assignments have not changed.
  last_persisted_window_state: Option<WindowWorkspaceMap>,

  /// Sender for emitting WM-related events.
  event_tx: mpsc::UnboundedSender<WmEvent>,

  /// Sender for gracefully shutting down the WM.
  exit_tx: mpsc::UnboundedSender<()>,
}

impl WmState {
  pub fn new(
    dispatcher: Dispatcher,
    event_tx: mpsc::UnboundedSender<WmEvent>,
    exit_tx: mpsc::UnboundedSender<()>,
  ) -> Self {
    Self {
      root_container: RootContainer::new(),
      dispatcher,
      pending_sync: PendingSync::default(),
      prev_effects_window: None,
      recent_workspace_name: None,
      unmanaged_or_minimized_timestamp: None,
      binding_modes: Vec::new(),
      ignored_windows: Vec::new(),
      is_paused: false,
      is_focus_synced: false,
      has_initialized: false,
      last_persisted_window_state: None,
      event_tx,
      exit_tx,
    }
  }

  /// Populates the initial WM state by creating containers for all
  /// existing windows and monitors.
  pub fn populate(
    &mut self,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    // Get the originally focused window when the WM was started.
    let focused_window = self.dispatcher.focused_window().ok();

    // Create a monitor, and consequently a workspace, for each detected
    // native monitor.
    let displays = self
      .dispatcher
      .sorted_displays()?
      .into_iter()
      .filter_map(|native_display| {
        NativeMonitorProperties::try_from(&native_display)
          .ok()
          .map(|native_properties| (native_display, native_properties))
      })
      .collect::<Vec<_>>();

    let initial_displayed_workspaces =
      self.populate_monitors(displays, config)?;

    let saved_window_workspaces =
      if config.value.general.restore_window_workspaces {
        window_state::load_window_state(&config.path)
      } else {
        WindowWorkspaceMap::new()
      };

    // Manage windows in reverse z-order (bottom to top). This helps to
    // preserve the original stacking order.
    for native_window in
      self.dispatcher.visible_windows()?.into_iter().rev()
    {
      let Some(nearest_monitor) = self.nearest_monitor(&native_window)
      else {
        continue;
      };

      let Some(nearest_workspace) = nearest_monitor.displayed_workspace()
      else {
        continue;
      };

      let Some(native_properties) =
        check_is_manageable(&native_window).unwrap_or(None)
      else {
        continue;
      };

      self.manage_and_restore_initial_window(
        native_window,
        native_properties,
        &nearest_monitor,
        nearest_workspace,
        &saved_window_workspaces,
        config,
      )?;
    }

    self.finalize_populate(
      focused_window.as_ref(),
      &initial_displayed_workspaces,
      config,
    )?;

    platform_sync(self, config)?;
    self.has_initialized = true;
    self.persist_window_state(config);

    Ok(())
  }

  #[cfg(test)]
  pub(crate) fn populate_for_test(
    &mut self,
    displays: Vec<(Display, NativeMonitorProperties)>,
    visible_windows: Vec<(NativeWindow, NativeWindowProperties, usize)>,
    focused_window: Option<&NativeWindow>,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    let initial_displayed_workspaces =
      self.populate_monitors(displays, config)?;

    let saved_window_workspaces =
      if config.value.general.restore_window_workspaces {
        window_state::load_window_state(&config.path)
      } else {
        WindowWorkspaceMap::new()
      };

    let monitors = self.monitors();

    for (native_window, native_properties, monitor_idx) in
      visible_windows.into_iter().rev()
    {
      let Some(nearest_monitor) = monitors.get(monitor_idx).cloned()
      else {
        continue;
      };

      let Some(nearest_workspace) = nearest_monitor.displayed_workspace()
      else {
        continue;
      };

      self.manage_and_restore_initial_window(
        native_window,
        native_properties,
        &nearest_monitor,
        nearest_workspace,
        &saved_window_workspaces,
        config,
      )?;
    }

    self.finalize_populate(
      focused_window,
      &initial_displayed_workspaces,
      config,
    )?;

    self.has_initialized = true;
    self.persist_window_state(config);

    Ok(())
  }

  /// Populates monitors and their initial workspaces, returning each
  /// monitor paired with its initially displayed workspace.
  fn populate_monitors(
    &mut self,
    displays: Vec<(Display, NativeMonitorProperties)>,
    config: &UserConfig,
  ) -> anyhow::Result<Vec<(Monitor, Workspace)>> {
    for (native_display, native_properties) in displays {
      let monitor = add_monitor(native_display, native_properties, self)?;
      move_bounded_workspaces_to_new_monitor(&monitor, self, config)?;
    }

    Ok(
      self
        .monitors()
        .into_iter()
        .filter_map(|monitor| {
          monitor
            .displayed_workspace()
            .map(|workspace| (monitor, workspace))
        })
        .collect(),
    )
  }

  /// Manages a pre-existing window during startup and, if opted in and a
  /// valid saved workspace exists for its `WindowId`, moves it to that
  /// workspace.
  fn manage_and_restore_initial_window(
    &mut self,
    native_window: NativeWindow,
    native_properties: NativeWindowProperties,
    nearest_monitor: &Monitor,
    nearest_workspace: Workspace,
    saved_window_workspaces: &WindowWorkspaceMap,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    let window_id = native_window.id();

    let Some(window) = manage_window_with_properties(
      native_window,
      native_properties,
      nearest_monitor,
      Some(nearest_workspace.into()),
      self,
      config,
    )?
    else {
      return Ok(());
    };

    let Some(saved_workspace_name) =
      saved_window_workspaces.get(&window_id)
    else {
      return Ok(());
    };

    // Verify that the saved workspace name still exists in user config.
    let Some(workspace_config) = config
      .value
      .workspaces
      .iter()
      .find(|workspace_config| {
        workspace_config.name == *saved_workspace_name
      })
      .cloned()
    else {
      return Ok(());
    };

    // Skip if the window is already on the saved workspace.
    if window.workspace().is_some_and(|workspace| {
      workspace.config().name == *saved_workspace_name
    }) {
      return Ok(());
    }

    // Activate the workspace if it isn't active yet. Respect
    // `bind_to_monitor` when the bound monitor is present; otherwise pass
    // the window's nearest monitor so startup doesn't depend on
    // `focused_container()`.
    if self.workspace_by_name(saved_workspace_name).is_none() {
      let has_bound_monitor =
        workspace_config.bind_to_monitor.is_some_and(|index| {
          self
            .monitors()
            .iter()
            .any(|monitor| monitor.index() == index as usize)
        });

      let target_monitor = if has_bound_monitor {
        None
      } else {
        Some(nearest_monitor.clone())
      };

      activate_workspace(
        Some(saved_workspace_name),
        target_monitor,
        self,
        config,
      )?;
    }

    move_window_to_workspace(
      window,
      WorkspaceTarget::Name(saved_workspace_name.clone()),
      self,
      config,
    )?;

    Ok(())
  }

  /// Restores focus and clean displayed workspaces across all monitors
  /// after initial window management and workspace restoration.
  fn finalize_populate(
    &mut self,
    focused_window: Option<&NativeWindow>,
    initial_displayed_workspaces: &[(Monitor, Workspace)],
    config: &UserConfig,
  ) -> anyhow::Result<()> {
    let container_to_focus: Container = focused_window
      .and_then(|focused_window| {
        self.window_from_native(focused_window).map(Into::into)
      })
      .or_else(|| self.windows().pop().map(Into::into))
      .or_else(|| self.workspaces().pop().map(Into::into))
      .context("Failed to get container to focus.")?;

    if config.value.general.restore_window_workspaces {
      let focused_monitor_id =
        container_to_focus.monitor().map(|monitor| monitor.id());

      // Ensure non-focused monitors display a valid workspace: prefer
      // their initially displayed workspace if it is non-empty, otherwise
      // a non-empty workspace on that monitor, otherwise their initially
      // displayed workspace.
      for (monitor, initial_workspace) in initial_displayed_workspaces {
        if Some(monitor.id()) == focused_monitor_id {
          continue;
        }

        let initial_is_attached = initial_workspace
          .monitor()
          .is_some_and(|m| m.id() == monitor.id());

        let workspace_to_display =
          if initial_is_attached && initial_workspace.has_children() {
            Some(initial_workspace.clone())
          } else {
            monitor
              .workspaces()
              .into_iter()
              .find(CommonGetters::has_children)
              .or_else(|| {
                initial_is_attached.then(|| initial_workspace.clone())
              })
              .or_else(|| monitor.displayed_workspace())
          };

        if let Some(workspace) = workspace_to_display {
          let target_container = workspace
            .descendant_focus_order()
            .next()
            .unwrap_or_else(|| workspace.clone().into());

          set_focused_descendant(
            &target_container,
            Some(&workspace.into()),
          );
        }
      }
    }

    set_focused_descendant(&container_to_focus, None);
    self.is_focus_synced = true;

    if config.value.general.restore_window_workspaces {
      // Deactivate empty workspaces that are neither displayed nor
      // `keep_alive` (e.g. initial workspaces whose windows were all
      // restored elsewhere, or workspaces briefly created by
      // `move --workspace` rules before saved state took precedence).
      for workspace in self.workspaces() {
        if !workspace.config().keep_alive
          && !workspace.has_children()
          && !workspace.is_displayed()
        {
          deactivate_workspace(workspace, self)?;
        }
      }
    }

    self
      .pending_sync
      .queue_focus_change()
      .queue_all_effects_update();

    for workspace in self.workspaces() {
      self.pending_sync.queue_workspace_to_reorder(workspace);
    }

    Ok(())
  }

  /// Collects the current mapping of managed window IDs to workspace
  /// names.
  #[must_use]
  pub fn window_workspace_snapshot(&self) -> WindowWorkspaceMap {
    self
      .windows()
      .into_iter()
      .filter_map(|window| {
        window
          .workspace()
          .map(|workspace| (window.native().id(), workspace.config().name))
      })
      .collect()
  }

  /// Persists the current window-to-workspace snapshot if persistence is
  /// enabled and the snapshot has changed since the last write.
  pub fn persist_window_state(&mut self, config: &UserConfig) {
    if !config.value.general.restore_window_workspaces {
      self.last_persisted_window_state = None;
      return;
    }

    let snapshot = self.window_workspace_snapshot();
    if self.last_persisted_window_state.as_ref() == Some(&snapshot) {
      return;
    }

    match window_state::save_window_state(&config.path, &snapshot) {
      Ok(()) => {
        self.last_persisted_window_state = Some(snapshot);
      }
      Err(err) => {
        warn!("Failed to persist window state: {:?}", err);
      }
    }
  }

  /// Unconditionally flushes the current window-to-workspace snapshot to
  /// disk when persistence is enabled (used on graceful shutdown).
  pub fn flush_window_state(&mut self, config: &UserConfig) {
    if !config.value.general.restore_window_workspaces {
      self.last_persisted_window_state = None;
      return;
    }

    let snapshot = self.window_workspace_snapshot();
    match window_state::save_window_state(&config.path, &snapshot) {
      Ok(()) => {
        self.last_persisted_window_state = Some(snapshot);
      }
      Err(err) => {
        warn!("Failed to flush window state: {:?}", err);
      }
    }
  }

  pub fn monitors(&self) -> Vec<Monitor> {
    self.root_container.monitors()
  }

  pub fn workspaces(&self) -> Vec<Workspace> {
    self
      .monitors()
      .iter()
      .flat_map(Monitor::workspaces)
      .collect()
  }

  /// Gets workspaces sorted by their position in the user config.
  pub fn sorted_workspaces(&self, config: &UserConfig) -> Vec<Workspace> {
    let mut workspaces = self.workspaces();
    config.sort_workspaces(&mut workspaces);
    workspaces
  }

  pub fn windows(&self) -> Vec<WindowContainer> {
    self
      .root_container
      .descendants()
      .filter_map(|container| container.try_into().ok())
      .collect()
  }

  /// Gets the monitor that encompasses the largest portion of a given
  /// window.
  ///
  /// Defaults to the first monitor if the nearest monitor is invalid.
  pub fn nearest_monitor(
    &self,
    native_window: &NativeWindow,
  ) -> Option<Monitor> {
    self
      .monitor_from_native(
        &self.dispatcher.nearest_display(native_window).ok()?,
      )
      .or(self.monitors().first().cloned())
  }

  /// Gets monitor that corresponds to the given `Display`.
  pub fn monitor_from_native(
    &self,
    native_display: &Display,
  ) -> Option<Monitor> {
    self
      .monitors()
      .into_iter()
      .find(|monitor| monitor.native() == *native_display)
  }

  /// Gets the closest monitor in a given direction.
  ///
  /// Uses i3wm's algorithm for finding best guess.
  pub fn monitor_in_direction(
    &self,
    origin_monitor: &Monitor,
    direction: &Direction,
  ) -> anyhow::Result<Option<Monitor>> {
    let origin_rect = origin_monitor.native_properties().bounds;

    // Create a tuple of monitors and their rect.
    let monitors_with_rect = self
      .monitors()
      .into_iter()
      .map(|monitor| {
        let rect = monitor.native_properties().bounds;
        anyhow::Ok((monitor, rect))
      })
      .try_collect::<Vec<_>>()?;

    let closest_monitor = monitors_with_rect
      .into_iter()
      .filter(|(_, rect)| match direction {
        Direction::Right => {
          rect.x() > origin_rect.x() && rect.y_overlap(&origin_rect) > 0
        }
        Direction::Left => {
          rect.x() < origin_rect.x() && rect.y_overlap(&origin_rect) > 0
        }
        Direction::Down => {
          rect.y() > origin_rect.y() && rect.x_overlap(&origin_rect) > 0
        }
        Direction::Up => {
          rect.y() < origin_rect.y() && rect.x_overlap(&origin_rect) > 0
        }
      })
      .min_by(|(_, rect_a), (_, rect_b)| match direction {
        Direction::Right => rect_a.x().cmp(&rect_b.x()),
        Direction::Left => rect_b.x().cmp(&rect_a.x()),
        Direction::Down => rect_a.y().cmp(&rect_b.y()),
        Direction::Up => rect_b.y().cmp(&rect_a.y()),
      })
      .map(|(monitor, _)| monitor);

    Ok(closest_monitor)
  }

  /// Determines the preferred hide corner for each monitor. Used for
  /// [`HideMethod::PlaceInCorner`].
  ///
  /// The corner is chosen by simulating a 400x400 window frame in the
  /// bottom-left and bottom-right of the monitor's working area, then
  /// picking the side that overlaps the least with other monitors'
  /// working areas (ties favor bottom-right).
  pub fn monitors_by_hide_corner(&self) -> Vec<(Monitor, HideCorner)> {
    const TEST_FRAME_SIZE: i32 = 400;
    const VISIBLE_SLIVER: i32 = 1;

    let monitors = self.monitors();
    let working_areas = monitors
      .iter()
      .map(|monitor| monitor.native_properties().working_area)
      .collect::<Vec<_>>();

    monitors
      .into_iter()
      .enumerate()
      .map(|(idx, monitor)| {
        let monitor_rect = &working_areas[idx];
        let test_frame_y = monitor_rect.bottom - TEST_FRAME_SIZE;

        let left_test_frame = Rect::from_xy(
          monitor_rect.left - TEST_FRAME_SIZE + VISIBLE_SLIVER,
          test_frame_y,
          TEST_FRAME_SIZE,
          TEST_FRAME_SIZE,
        );

        let right_test_frame = Rect::from_xy(
          monitor_rect.right - VISIBLE_SLIVER,
          test_frame_y,
          TEST_FRAME_SIZE,
          TEST_FRAME_SIZE,
        );

        let overlap_area = |test_frame: &Rect| -> i32 {
          working_areas
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != idx)
            .map(|(_, rect)| test_frame.intersection_area(rect))
            .sum()
        };

        let left_overlap = overlap_area(&left_test_frame);
        let right_overlap = overlap_area(&right_test_frame);

        let corner = if left_overlap < right_overlap {
          HideCorner::BottomLeft
        } else {
          HideCorner::BottomRight
        };

        (monitor, corner)
      })
      .collect()
  }

  /// Gets window that corresponds to the given `NativeWindow`.
  pub fn window_from_native(
    &self,
    native_window: &NativeWindow,
  ) -> Option<WindowContainer> {
    self
      .windows()
      .into_iter()
      .find(|window| &*window.native() == native_window)
  }

  pub fn workspace_by_name(
    &self,
    workspace_name: &str,
  ) -> Option<Workspace> {
    self
      .workspaces()
      .into_iter()
      .find(|workspace| workspace.config().name == workspace_name)
  }

  /// Gets a workspace and its name by the given target.
  ///
  /// Returns a tuple of the workspace name and the `Workspace` instance
  /// if active.
  #[allow(clippy::too_many_lines)]
  pub fn workspace_by_target(
    &self,
    origin_workspace: &Workspace,
    target: WorkspaceTarget,
    config: &UserConfig,
  ) -> anyhow::Result<(Option<String>, Option<Workspace>)> {
    let (name, workspace) = match target {
      WorkspaceTarget::Name(name) => {
        #[allow(clippy::match_bool)]
        match origin_workspace.config().name == name {
          false => (Some(name.clone()), self.workspace_by_name(&name)),
          // Toggle the workspace if it's already focused.
          true if config.value.general.toggle_workspace_on_refocus => (
            self.recent_workspace_name.clone(),
            self
              .recent_workspace_name
              .as_ref()
              .and_then(|name| self.workspace_by_name(name)),
          ),
          true => (None, None),
        }
      }
      WorkspaceTarget::Recent => (
        self.recent_workspace_name.clone(),
        self
          .recent_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name)),
      ),
      WorkspaceTarget::NextActive => {
        let active_workspaces = self.sorted_workspaces(config);
        let origin_index = active_workspaces
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of given workspace.")?;

        let next_active_workspace = active_workspaces
          .get(origin_index + 1)
          .or_else(|| active_workspaces.first());

        (
          next_active_workspace.map(|workspace| workspace.config().name),
          next_active_workspace.cloned(),
        )
      }
      WorkspaceTarget::PreviousActive => {
        let active_workspaces = self.sorted_workspaces(config);
        let origin_index = active_workspaces
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of given workspace.")?;

        let prev_active_workspace = active_workspaces.get(
          origin_index
            .checked_sub(1)
            .unwrap_or(active_workspaces.len() - 1),
        );

        (
          prev_active_workspace.map(|workspace| workspace.config().name),
          prev_active_workspace.cloned(),
        )
      }
      WorkspaceTarget::NextActiveInMonitor => {
        let monitor = origin_workspace
          .monitor()
          .context("No monitor in workspace")?;

        let mut workspace_in_monitor = monitor.workspaces();
        config.sort_workspaces(&mut workspace_in_monitor);

        let origin_index = workspace_in_monitor
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of give workspace")?;

        let next_active_workspace_in_monitor = workspace_in_monitor
          .get(origin_index + 1)
          .or_else(|| workspace_in_monitor.first());

        (
          next_active_workspace_in_monitor
            .map(|workspace| workspace.config().name),
          next_active_workspace_in_monitor.cloned(),
        )
      }
      WorkspaceTarget::PreviousActiveInMonitor => {
        let monitor = origin_workspace
          .monitor()
          .context("No monitor in workspace")?;

        let mut workspace_in_monitor = monitor.workspaces();
        config.sort_workspaces(&mut workspace_in_monitor);

        let origin_index = workspace_in_monitor
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of give workspace")?;

        let prev_active_workspace_in_monitor = workspace_in_monitor.get(
          origin_index
            .checked_sub(1)
            .unwrap_or(workspace_in_monitor.len() - 1),
        );

        (
          prev_active_workspace_in_monitor
            .map(|workspace| workspace.config().name),
          prev_active_workspace_in_monitor.cloned(),
        )
      }
      WorkspaceTarget::Next => {
        let workspaces = &config.value.workspaces;
        let origin_name = origin_workspace.config().name.clone();
        let origin_index = workspaces
          .iter()
          .position(|workspace| workspace.name == origin_name)
          .context("Failed to get index of given workspace.")?;

        let next_workspace_config = workspaces
          .get(origin_index + 1)
          .or_else(|| workspaces.first());

        let next_workspace_name =
          next_workspace_config.map(|config| config.name.clone());

        let next_workspace = next_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name));

        (next_workspace_name, next_workspace)
      }
      WorkspaceTarget::Previous => {
        let workspaces = &config.value.workspaces;
        let origin_name = origin_workspace.config().name.clone();
        let origin_index = workspaces
          .iter()
          .position(|workspace| workspace.name == origin_name)
          .context("Failed to get index of given workspace.")?;

        let previous_workspace_config = workspaces.get(
          origin_index.checked_sub(1).unwrap_or(workspaces.len() - 1),
        );

        let previous_workspace_name =
          previous_workspace_config.map(|config| config.name.clone());

        let previous_workspace = previous_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name));

        (previous_workspace_name, previous_workspace)
      }

      WorkspaceTarget::Direction(direction) => {
        let origin_monitor =
          origin_workspace.monitor().context("No focused monitor.")?;

        let target_workspace = self
          .monitor_in_direction(&origin_monitor, &direction)?
          .and_then(|monitor| monitor.displayed_workspace());

        (
          target_workspace
            .as_ref()
            .map(|workspace| workspace.config().name),
          target_workspace,
        )
      }
    };

    Ok((name, workspace))
  }

  /// Gets windows that should be redrawn.
  ///
  /// When redrawing after a command that changes a window's type (e.g.
  /// tiling -> floating), the original detached window might still be
  /// queued for a redraw and should be filtered out.
  pub fn windows_to_redraw(&self) -> Vec<WindowContainer> {
    self
      .pending_sync
      .containers_to_redraw()
      .values()
      .flat_map(CommonGetters::self_and_descendants)
      .filter(|container| !container.is_detached())
      .filter_map(|container| container.try_into().ok())
      .collect()
  }

  /// Gets the currently focused container. This can either be a window or
  /// a workspace without any descendant windows.
  pub fn focused_container(&self) -> Option<Container> {
    self.root_container.descendant_focus_order().next()
  }

  /// Emits a WM event through an MSPC channel.
  ///
  /// Does not emit events while the WM is paused or populating initial
  /// state. This is to prevent events (e.g. workspace activation events)
  /// from being emitted via IPC server before the initial state is
  /// prepared.
  pub fn emit_event(&self, event: WmEvent) {
    if self.has_initialized
      && (!self.is_paused || matches!(event, WmEvent::PauseChanged { .. }))
    {
      if let Err(err) = self.event_tx.send(event) {
        warn!("Failed to send event: {}", err);
      }
    }
  }

  /// Starts graceful shutdown via an MSPC channel.
  pub fn emit_exit(&self) -> anyhow::Result<()> {
    self.exit_tx.send(())?;
    Ok(())
  }

  pub fn container_by_id(&self, id: Uuid) -> Option<Container> {
    self
      .root_container
      .self_and_descendants()
      .find(|container| container.id() == id)
  }

  /// Gets container to focus after the given window is unmanaged,
  /// minimized, or moved to another workspace.
  pub fn focus_target_after_removal(
    &self,
    removed_window: &WindowContainer,
  ) -> Option<Container> {
    // If the removed window is not focused, no need to change focus.
    if self.focused_container() != Some(removed_window.clone().into()) {
      return None;
    }

    // Get descendant focus order excluding the removed container.
    let workspace = removed_window.workspace()?;
    let descendant_focus_order = workspace
      .descendant_focus_order()
      .filter(|descendant| descendant.id() != removed_window.id())
      .collect::<Vec<_>>();

    // Get focus target that matches the removed window type. This applies
    // for windows that aren't in a minimized state.
    let focus_target_of_type = descendant_focus_order
      .iter()
      .filter_map(|descendant| descendant.as_window_container().ok())
      .find(|descendant| {
        matches!(
          (descendant.state(), removed_window.state()),
          (WindowState::Tiling, WindowState::Tiling)
            | (WindowState::Floating(_), WindowState::Floating(_))
            | (WindowState::Fullscreen(_), WindowState::Fullscreen(_))
        )
      })
      .map(Into::into);

    if focus_target_of_type.is_some() {
      return focus_target_of_type;
    }

    let non_minimized_focus_target = descendant_focus_order
      .iter()
      .filter_map(|descendant| descendant.as_window_container().ok())
      .find(|descendant| descendant.state() != WindowState::Minimized)
      .map(Into::into);

    non_minimized_focus_target
      .or(descendant_focus_order.first().cloned())
      .or(Some(workspace.into()))
  }

  /// Returns all containers that contain the given point.
  #[allow(clippy::unused_self)]
  pub fn containers_at_point(
    &self,
    origin_container: &Container,
    point: &Point,
  ) -> Vec<Container> {
    origin_container
      .descendants()
      .filter(|descendant| {
        descendant
          .to_rect()
          .is_ok_and(|rect| rect.contains_point(point))
      })
      .collect()
  }

  /// Returns the monitor that contains the given point.
  pub fn monitor_at_point(&self, point: &Point) -> Option<Monitor> {
    self
      .monitors()
      .iter()
      .find(|monitor| {
        monitor
          .to_rect()
          .is_ok_and(|rect| rect.contains_point(point))
      })
      .cloned()
  }

  /// Cleans up windows that are no longer alive.
  ///
  /// This addresses the "ghost window" issue where applications may
  /// terminate without sending window destroy events, leaving invalid
  /// windows in WM state.
  ///
  /// See: <https://github.com/glzr-io/glazewm/issues/1219>
  pub fn cleanup_invalid_windows(&mut self) -> anyhow::Result<()> {
    let invalid_windows = self
      .windows()
      .into_iter()
      .filter(|window| !window.native().is_valid());

    for window in invalid_windows {
      tracing::info!("Removing invalid window: {}", window);
      unmanage_window(window, self)?;
    }

    // Prune ignored windows that are no longer valid.
    self.ignored_windows.retain(NativeWindow::is_valid);

    Ok(())
  }
}

impl Drop for WmState {
  fn drop(&mut self) {
    // Unit tests populate `WmState` with mock window handles that must not
    // invoke platform windowing APIs on drop.
    if cfg!(test) {
      return;
    }

    let managed_windows = self.windows();

    for window in &managed_windows {
      // Redraw windows to their intended positions. On macOS, this will
      // unhide windows that are on other workspaces.
      if let Ok(rect) = window.to_rect() {
        if let Err(err) = window.native().set_frame(&rect) {
          warn!("Failed to redraw window on cleanup: {:?}", err);
        }
      }

      // Reset any effects on Windows.
      #[cfg(target_os = "windows")]
      {
        if let Err(err) = window.native().show() {
          warn!("Failed to show window: {:?}", err);
        }

        let _ = window.native().set_taskbar_visibility(true);
        let _ = window.native().set_border_color(None);
        let _ = window
          .native()
          .set_transparency(&OpacityValue::from_alpha(u8::MAX));
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
  };

  use tokio::sync::mpsc;
  use wm_common::{
    InvokeCommand, InvokeMoveCommand, MatchType, ParsedConfig,
    WindowMatchConfig, WindowRuleConfig, WindowRuleEvent, WindowState,
    WorkspaceConfig,
  };
  use wm_platform::{Dispatcher, Display, NativeWindow, Rect, WindowId};

  use crate::{
    commands::window::move_window_to_workspace,
    models::{
      NativeMonitorProperties, NativeWindowProperties, WorkspaceTarget,
    },
    traits::{CommonGetters, WindowGetters},
    user_config::UserConfig,
    window_state::{
      load_window_state, save_window_state, window_state_path,
      WindowWorkspaceMap,
    },
    wm_state::WmState,
  };

  static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

  struct TempDir(PathBuf);

  impl TempDir {
    fn new(prefix: &str) -> Self {
      let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
      let path = std::env::temp_dir().join(format!(
        "glazewm_wm_state_{prefix}_{}_{id}",
        std::process::id()
      ));
      fs::create_dir_all(&path).unwrap();
      Self(path)
    }

    fn config_path(&self) -> PathBuf {
      self.0.join("config.yaml")
    }
  }

  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = fs::remove_dir_all(&self.0);
    }
  }

  fn new_test_state() -> WmState {
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (exit_tx, _exit_rx) = mpsc::unbounded_channel();
    WmState::new(Dispatcher::mock(), event_tx, exit_tx)
  }

  fn make_workspaces(names: &[&str]) -> Vec<WorkspaceConfig> {
    names
      .iter()
      .map(|name| WorkspaceConfig {
        name: (*name).to_string(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: false,
      })
      .collect()
  }

  fn make_display(index: i32) -> (Display, NativeMonitorProperties) {
    let x = index * 1920;
    let props = NativeMonitorProperties::mock()
      .device_name(format!("DISPLAY{index}"))
      .bounds(Rect::from_xy(x, 0, 1920, 1080))
      .working_area(Rect::from_xy(x, 0, 1920, 1040))
      .call();
    (Display::mock(), props)
  }

  fn make_window(
    id: WindowId,
    process_name: &str,
    title: &str,
    monitor_idx: usize,
  ) -> (NativeWindow, NativeWindowProperties, usize) {
    let props = NativeWindowProperties::mock()
      .process_name(process_name.to_string())
      .title(title.to_string())
      .call();
    (NativeWindow::mock_with_id(id), props, monitor_idx)
  }

  fn workspace_name_for(state: &WmState, id: WindowId) -> Option<String> {
    state
      .windows()
      .into_iter()
      .find(|window| window.native().id() == id)
      .and_then(|window| window.workspace())
      .map(|workspace| workspace.config().name)
  }

  #[test]
  fn sample_config_disables_restore_by_default() {
    let sample_yaml =
      include_str!("../../../resources/assets/sample-config.yaml");
    let parsed: ParsedConfig = serde_yaml::from_str(sample_yaml).unwrap();

    assert!(!parsed.general.restore_window_workspaces);
    assert!(!ParsedConfig::default().general.restore_window_workspaces);
  }

  #[test]
  fn flag_disabled_does_not_read_or_write_state_file() {
    let dir = TempDir::new("flag_disabled");
    let config_path = dir.config_path();
    let state_path = window_state_path(&config_path).unwrap();

    let mut parsed = ParsedConfig::default();
    parsed.general.restore_window_workspaces = false;
    parsed.workspaces = make_workspaces(&["1", "2", "3"]);
    let mut config = UserConfig::from_parsed(config_path.clone(), parsed);

    // 1) When no state file exists, startup must not create one.
    let mut state = new_test_state();
    let w1 = make_window(WindowId(101), "app", "One", 0);
    state
      .populate_for_test(
        vec![make_display(0)],
        vec![w1],
        None,
        &mut config,
      )
      .unwrap();

    assert!(!state_path.exists());
    assert_eq!(
      workspace_name_for(&state, WindowId(101)).as_deref(),
      Some("1")
    );

    // 2) Even if a state file already exists, startup must neither read
    //    nor overwrite it when the flag is disabled.
    let sentinel = r#"{"version":1,"windows":{"101":{"workspace":"3"}}}"#;
    fs::write(&state_path, sentinel).unwrap();

    let mut state2 = new_test_state();
    let w1_again = make_window(WindowId(101), "app", "One", 0);
    state2
      .populate_for_test(
        vec![make_display(0)],
        vec![w1_again],
        None,
        &mut config,
      )
      .unwrap();

    assert_eq!(
      workspace_name_for(&state2, WindowId(101)).as_deref(),
      Some("1")
    );
    assert_eq!(fs::read_to_string(&state_path).unwrap(), sentinel);
  }

  #[test]
  fn restores_windows_across_workspaces_and_prunes_dead_ids() {
    let dir = TempDir::new("multi_workspace");
    let config_path = dir.config_path();

    let mut saved = WindowWorkspaceMap::new();
    saved.insert(WindowId(101), "1".to_string());
    saved.insert(WindowId(102), "2".to_string());
    saved.insert(WindowId(103), "4".to_string());
    saved.insert(WindowId(999), "3".to_string()); // Dead window ID.
    save_window_state(&config_path, &saved).unwrap();

    let mut parsed = ParsedConfig::default();
    parsed.general.restore_window_workspaces = true;
    parsed.workspaces = make_workspaces(&["1", "2", "3", "4"]);
    let mut config = UserConfig::from_parsed(config_path.clone(), parsed);

    let mut state = new_test_state();
    let w1 = make_window(WindowId(101), "app", "One", 0);
    let w2 = make_window(WindowId(102), "app", "Two", 0);
    let w3 = make_window(WindowId(103), "app", "Three", 0);
    let focused = w1.0.clone();

    state
      .populate_for_test(
        vec![make_display(0)],
        vec![w1, w2, w3],
        Some(&focused),
        &mut config,
      )
      .unwrap();

    assert_eq!(
      workspace_name_for(&state, WindowId(101)).as_deref(),
      Some("1")
    );
    assert_eq!(
      workspace_name_for(&state, WindowId(102)).as_deref(),
      Some("2")
    );
    assert_eq!(
      workspace_name_for(&state, WindowId(103)).as_deref(),
      Some("4")
    );
    assert!(state.workspace_by_name("3").is_none());

    // Dead window ID 999 should be pruned from the persisted file.
    let persisted = load_window_state(&config_path);
    assert_eq!(persisted.len(), 3);
    assert!(!persisted.contains_key(&WindowId(999)));
    assert_eq!(
      persisted.get(&WindowId(101)).map(String::as_str),
      Some("1")
    );
    assert_eq!(
      persisted.get(&WindowId(102)).map(String::as_str),
      Some("2")
    );
    assert_eq!(
      persisted.get(&WindowId(103)).map(String::as_str),
      Some("4")
    );
  }

  #[test]
  fn respects_bind_to_monitor_and_nearest_monitor_fallback() {
    let dir = TempDir::new("bind_to_monitor");
    let config_path = dir.config_path();

    let mut saved = WindowWorkspaceMap::new();
    // Bound to monitor 1.
    saved.insert(WindowId(201), "4".to_string());
    // Unbound -> nearest monitor (0).
    saved.insert(WindowId(202), "5".to_string());
    // Bound to disconnected monitor 9 -> nearest monitor (0).
    saved.insert(WindowId(203), "6".to_string());
    save_window_state(&config_path, &saved).unwrap();

    let mut parsed = ParsedConfig::default();
    parsed.general.restore_window_workspaces = true;
    parsed.workspaces = vec![
      WorkspaceConfig {
        name: "1".to_string(),
        display_name: None,
        bind_to_monitor: Some(0),
        keep_alive: false,
      },
      WorkspaceConfig {
        name: "2".to_string(),
        display_name: None,
        bind_to_monitor: Some(1),
        keep_alive: false,
      },
      WorkspaceConfig {
        name: "4".to_string(),
        display_name: None,
        bind_to_monitor: Some(1),
        keep_alive: false,
      },
      WorkspaceConfig {
        name: "5".to_string(),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: false,
      },
      WorkspaceConfig {
        name: "6".to_string(),
        display_name: None,
        bind_to_monitor: Some(9),
        keep_alive: false,
      },
    ];
    let mut config = UserConfig::from_parsed(config_path, parsed);

    let mut state = new_test_state();
    // All three windows physically start on monitor 0.
    let w1 = make_window(WindowId(201), "app", "Bound", 0);
    let w2 = make_window(WindowId(202), "app", "Unbound", 0);
    let w3 = make_window(WindowId(203), "app", "DisconnectedBound", 0);

    state
      .populate_for_test(
        vec![make_display(0), make_display(1)],
        vec![w1, w2, w3],
        None,
        &mut config,
      )
      .unwrap();

    let ws4 = state.workspace_by_name("4").unwrap();
    let ws5 = state.workspace_by_name("5").unwrap();
    let ws6 = state.workspace_by_name("6").unwrap();

    assert_eq!(ws4.monitor().unwrap().index(), 1);
    assert_eq!(ws5.monitor().unwrap().index(), 0);
    assert_eq!(ws6.monitor().unwrap().index(), 0);

    assert_eq!(
      workspace_name_for(&state, WindowId(201)).as_deref(),
      Some("4")
    );
    assert_eq!(
      workspace_name_for(&state, WindowId(202)).as_deref(),
      Some("5")
    );
    assert_eq!(
      workspace_name_for(&state, WindowId(203)).as_deref(),
      Some("6")
    );
  }

  #[test]
  fn stale_workspace_name_falls_back_to_default_placement() {
    let dir = TempDir::new("stale_workspace");
    let config_path = dir.config_path();

    let mut saved = WindowWorkspaceMap::new();
    saved.insert(WindowId(301), "removed-workspace".to_string());
    save_window_state(&config_path, &saved).unwrap();

    let mut parsed = ParsedConfig::default();
    parsed.general.restore_window_workspaces = true;
    parsed.workspaces = make_workspaces(&["1", "2"]);
    let mut config = UserConfig::from_parsed(config_path.clone(), parsed);

    let mut state = new_test_state();
    let w1 = make_window(WindowId(301), "app", "Stale", 0);
    state
      .populate_for_test(
        vec![make_display(0)],
        vec![w1],
        None,
        &mut config,
      )
      .unwrap();

    assert_eq!(
      workspace_name_for(&state, WindowId(301)).as_deref(),
      Some("1")
    );
    assert!(state.workspace_by_name("removed-workspace").is_none());

    // Persisted snapshot should now reflect the actual workspace ("1").
    let persisted = load_window_state(&config_path);
    assert_eq!(
      persisted.get(&WindowId(301)).map(String::as_str),
      Some("1")
    );
  }

  #[test]
  fn ignored_window_is_not_restored_or_persisted() {
    let dir = TempDir::new("ignored_window");
    let config_path = dir.config_path();

    let mut saved = WindowWorkspaceMap::new();
    saved.insert(WindowId(401), "3".to_string());
    saved.insert(WindowId(402), "2".to_string());
    save_window_state(&config_path, &saved).unwrap();

    let mut parsed = ParsedConfig::default();
    parsed.general.restore_window_workspaces = true;
    parsed.workspaces = make_workspaces(&["1", "2", "3"]);
    parsed.window_rules = vec![WindowRuleConfig {
      commands: vec![InvokeCommand::Ignore],
      match_window: vec![WindowMatchConfig {
        window_process: Some(MatchType::Equals {
          equals: "ignored-app".to_string(),
        }),
        ..WindowMatchConfig::default()
      }],
      on: vec![WindowRuleEvent::Manage],
      run_once: true,
    }];
    let mut config = UserConfig::from_parsed(config_path.clone(), parsed);

    let mut state = new_test_state();
    let ignored = make_window(WindowId(401), "ignored-app", "Ignored", 0);
    let normal = make_window(WindowId(402), "normal-app", "Normal", 0);

    state
      .populate_for_test(
        vec![make_display(0)],
        vec![ignored, normal],
        None,
        &mut config,
      )
      .unwrap();

    assert!(workspace_name_for(&state, WindowId(401)).is_none());
    assert!(state.workspace_by_name("3").is_none());
    assert_eq!(
      workspace_name_for(&state, WindowId(402)).as_deref(),
      Some("2")
    );

    let persisted = load_window_state(&config_path);
    assert!(!persisted.contains_key(&WindowId(401)));
    assert_eq!(
      persisted.get(&WindowId(402)).map(String::as_str),
      Some("2")
    );
  }

  #[test]
  fn saved_workspace_overrides_move_rule_and_keeps_other_rules() {
    let dir = TempDir::new("window_rules_precedence");
    let config_path = dir.config_path();

    let mut saved = WindowWorkspaceMap::new();
    saved.insert(WindowId(501), "2".to_string());
    save_window_state(&config_path, &saved).unwrap();

    let mut parsed = ParsedConfig::default();
    parsed.general.restore_window_workspaces = true;
    parsed.workspaces = make_workspaces(&["1", "2", "4"]);
    parsed.window_rules = vec![WindowRuleConfig {
      commands: vec![
        InvokeCommand::SetFloating {
          centered: Some(true),
          shown_on_top: Some(false),
          x_pos: None,
          y_pos: None,
          width: None,
          height: None,
        },
        InvokeCommand::Move(InvokeMoveCommand {
          direction: None,
          workspace_in_direction: None,
          workspace: Some("4".to_string()),
          next_active_workspace: false,
          prev_active_workspace: false,
          next_workspace: false,
          prev_workspace: false,
          next_active_workspace_on_monitor: false,
          prev_active_workspace_on_monitor: false,
          recent_workspace: false,
        }),
      ],
      match_window: vec![WindowMatchConfig {
        window_process: Some(MatchType::Equals {
          equals: "notes".to_string(),
        }),
        ..WindowMatchConfig::default()
      }],
      on: vec![WindowRuleEvent::Manage],
      run_once: true,
    }];
    let mut config = UserConfig::from_parsed(config_path, parsed);

    let mut state = new_test_state();
    let w1 = make_window(WindowId(501), "notes", "Notes", 0);
    state
      .populate_for_test(
        vec![make_display(0)],
        vec![w1],
        None,
        &mut config,
      )
      .unwrap();

    let window = state
      .windows()
      .into_iter()
      .find(|w| w.native().id() == WindowId(501))
      .unwrap();

    assert_eq!(window.workspace().unwrap().config().name, "2");
    assert!(matches!(window.state(), WindowState::Floating(_)));
    // Workspace "4" was emptied when saved workspace "2" took precedence
    // and should be deactivated cleanly.
    assert!(state.workspace_by_name("4").is_none());
  }

  #[test]
  fn preserves_focused_window_and_other_monitors_displayed_workspaces() {
    let dir = TempDir::new("final_focus_and_display");
    let config_path = dir.config_path();

    // Monitor 0 initially displays "1"; monitor 1 initially displays "2".
    // Both monitors also have windows restored to hidden workspaces ("3"
    // and "4").
    let mut saved = WindowWorkspaceMap::new();
    saved.insert(WindowId(601), "1".to_string());
    saved.insert(WindowId(602), "3".to_string());
    saved.insert(WindowId(603), "2".to_string());
    saved.insert(WindowId(604), "4".to_string());
    save_window_state(&config_path, &saved).unwrap();

    let mut parsed = ParsedConfig::default();
    parsed.general.restore_window_workspaces = true;
    parsed.workspaces = make_workspaces(&["1", "2", "3", "4"]);
    let mut config = UserConfig::from_parsed(config_path, parsed);

    let mut state = new_test_state();
    // Remember `visible_windows` is iterated in reverse z-order, so items
    // at index 0 are processed last.
    let w_hidden_m0 = make_window(WindowId(602), "app", "HiddenM0", 0);
    let w_hidden_m1 = make_window(WindowId(604), "app", "HiddenM1", 1);
    let w_visible_m0 = make_window(WindowId(601), "app", "FocusedM0", 0);
    let w_visible_m1 = make_window(WindowId(603), "app", "VisibleM1", 1);
    let focused = w_visible_m0.0.clone();

    state
      .populate_for_test(
        vec![make_display(0), make_display(1)],
        vec![w_hidden_m0, w_hidden_m1, w_visible_m0, w_visible_m1],
        Some(&focused),
        &mut config,
      )
      .unwrap();

    let focused_window = state
      .focused_container()
      .unwrap()
      .as_window_container()
      .unwrap();
    assert_eq!(focused_window.native().id(), WindowId(601));

    let monitors = state.monitors();
    assert_eq!(
      monitors[0].displayed_workspace().unwrap().config().name,
      "1"
    );
    assert_eq!(
      monitors[1].displayed_workspace().unwrap().config().name,
      "2"
    );
  }

  #[test]
  fn other_monitor_prefers_non_empty_workspace_when_initial_is_empty() {
    let dir = TempDir::new("non_empty_fallback");
    let config_path = dir.config_path();

    // Monitor 0 initially displays "1" (focused window 701 stays on "1").
    // Monitor 1 initially displays "2", but its only window (702) is
    // restored to "4", leaving "2" empty.
    let mut saved = WindowWorkspaceMap::new();
    saved.insert(WindowId(701), "1".to_string());
    saved.insert(WindowId(702), "4".to_string());
    save_window_state(&config_path, &saved).unwrap();

    let mut parsed = ParsedConfig::default();
    parsed.general.restore_window_workspaces = true;
    parsed.workspaces = make_workspaces(&["1", "2", "3", "4"]);
    let mut config = UserConfig::from_parsed(config_path, parsed);

    let mut state = new_test_state();
    let w1 = make_window(WindowId(701), "app", "Focused", 0);
    let w2 = make_window(WindowId(702), "app", "OtherMonitor", 1);
    let focused = w1.0.clone();

    state
      .populate_for_test(
        vec![make_display(0), make_display(1)],
        vec![w1, w2],
        Some(&focused),
        &mut config,
      )
      .unwrap();

    let focused_window = state
      .focused_container()
      .unwrap()
      .as_window_container()
      .unwrap();
    assert_eq!(focused_window.native().id(), WindowId(701));

    let monitors = state.monitors();
    assert_eq!(
      monitors[0].displayed_workspace().unwrap().config().name,
      "1"
    );
    assert_eq!(
      monitors[1].displayed_workspace().unwrap().config().name,
      "4"
    );
    // Empty, non-displayed, non-keep_alive workspace "2" should be
    // deactivated.
    assert!(state.workspace_by_name("2").is_none());
  }

  #[test]
  fn persist_diffs_against_last_snapshot_and_flush_writes_unconditionally()
  {
    let dir = TempDir::new("diff_and_flush");
    let config_path = dir.config_path();
    let state_path = window_state_path(&config_path).unwrap();

    let mut parsed = ParsedConfig::default();
    parsed.general.restore_window_workspaces = true;
    parsed.workspaces = make_workspaces(&["1", "2"]);
    let mut config = UserConfig::from_parsed(config_path.clone(), parsed);

    let mut state = new_test_state();
    let w1 = make_window(WindowId(801), "app", "One", 0);
    state
      .populate_for_test(
        vec![make_display(0)],
        vec![w1],
        None,
        &mut config,
      )
      .unwrap();

    assert!(state_path.exists());

    // Remove the file externally; calling `persist_window_state` without
    // any state change should be a no-op because the snapshot matches the
    // cached last persisted state.
    fs::remove_file(&state_path).unwrap();
    state.persist_window_state(&config);
    assert!(!state_path.exists());

    // Move the window to workspace "2"; now the snapshot changed so
    // `persist_window_state` must write.
    let window = state.windows().into_iter().next().unwrap();
    move_window_to_workspace(
      window,
      WorkspaceTarget::Name("2".to_string()),
      &mut state,
      &config,
    )
    .unwrap();
    state.persist_window_state(&config);

    assert!(state_path.exists());
    assert_eq!(
      load_window_state(&config_path)
        .get(&WindowId(801))
        .map(String::as_str),
      Some("2")
    );

    // Removing the file again and calling `flush_window_state` must write
    // unconditionally.
    fs::remove_file(&state_path).unwrap();
    state.flush_window_state(&config);
    assert!(state_path.exists());
  }
}
