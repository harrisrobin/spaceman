use super::*;

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    pub(in crate::app) fn status(
        &self,
        failed: usize,
        outputs: &macos::DisplayOutputs,
    ) -> CycleStatus {
        self.status_for_visible(failed, &self.visible_workspaces(outputs), outputs)
    }

    pub(super) fn preview_layout(
        &self,
        workspace: WorkspaceId,
        output: crate::Rect,
    ) -> Vec<crate::Rect> {
        let mut layout = self.workspaces.engine(workspace).preview(output);
        if self.workspaces.deck(workspace).is_monocle() {
            layout.fill(output);
        }
        layout
    }

    pub(in crate::app) fn status_for_visible(
        &self,
        failed: usize,
        visible: &[ResolvedWorkspace],
        outputs: &macos::DisplayOutputs,
    ) -> CycleStatus {
        let active: Vec<_> = visible
            .iter()
            .filter(|resolved| self.scope.manages_selector(&resolved.selector))
            .map(|resolved| resolved.workspace)
            .collect();
        let drag_outline = self
            .gesture
            .as_ref()
            .and_then(|gesture| gesture.active_drag_outline(visible, &self.workspaces))
            .map(Box::new);
        CycleStatus {
            missing_frontmost_window: None,
            close_recheck: None,
            space_hold_until: None,
            layouts: self.status_layouts(visible, outputs).into_boxed_slice(),
            menu: self.workspace_menu(visible, outputs).into_boxed_slice(),
            active,
            failed,
            hud: None,
            window_overlay: None,
            drag_outline,
        }
    }

    /// A display's visible workspace and every other one holding windows, in order:
    /// the rows of its menu section and the stops of a swipe.
    pub(in crate::app) fn listed_workspaces(
        &self,
        display_id: &str,
        current: Option<WorkspaceId>,
        outputs: &macos::DisplayOutputs,
    ) -> Vec<WorkspaceId> {
        self.ordered_workspaces_for_display(display_id, outputs)
            .into_iter()
            .filter(|workspace| {
                let selector = self.workspaces.assignment(*workspace);
                self.workspaces.is_enabled(*workspace)
                    && self.scope.manages_selector(selector)
                    && outputs.resolve(selector).id == display_id
                    && (current == Some(*workspace)
                        || !self.workspaces.windows(*workspace).is_empty())
            })
            .collect()
    }

    /// `workspace`'s menu-bar glyph, its tiles in `preview` space.
    pub(in crate::app) fn workspace_preview(
        &self,
        workspace: WorkspaceId,
        preview: crate::Rect,
    ) -> UiHudLayout {
        if self.workspaces.deck(workspace).is_monocle() {
            UiHudLayout::Fullscreen
        } else {
            UiHudLayout::Split(self.preview_layout(workspace, preview))
        }
    }
}
