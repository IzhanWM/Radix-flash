//! The first-launch welcome screen (Swift `OnboardingView`,
//! `OnboardingFlowView` and `SignatureMapView`): a modal shown until it is
//! finished, remembered in the preferences, and shown again from Settings.
//!
//! Swift's last page offers the guided workspace tour, which is not ported
//! yet, so the flow finishes where that page would start. The Full Disk
//! Access page is macOS-only; elsewhere the flow is the welcome page alone.

use eframe::egui;

use crate::prefs::{OnboardingPage, Preferences};

/// Whether the Full Disk Access page applies on this platform.
const SHOWS_ACCESS_PAGE: bool = cfg!(target_os = "macos");

/// Swift `OnboardingFlowView`'s sheet width.
const WIDTH: f32 = 620.0;

/// Swift `SignatureMapView`'s frame.
const MAP_SIZE: f32 = 246.0;

/// Swift `FileActionError.fullDiskAccessSettingsUnavailable`.
const SETTINGS_UNAVAILABLE: &str = "Radix could not open Full Disk Access settings.";

/// Swift `FullDiskAccessStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FullDiskAccessStatus {
    #[allow(dead_code)] // Constructed once the status check is ported.
    Granted,
    #[allow(dead_code)] // Constructed once the status check is ported.
    NotGranted,
    Unknown,
}

/// Swift `SystemIntegration.fullDiskAccessStatus()`.
// TODO(M7): check the protected locations Swift probes (radix-platform).
const fn full_disk_access_status() -> FullDiskAccessStatus {
    FullDiskAccessStatus::Unknown
}

/// Where a button press leads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Page(OnboardingPage),
    OpenSettings,
    Finish,
}

#[derive(Debug, Default)]
pub struct Onboarding {
    is_open: bool,
    /// When the welcome page's map began to appear (Swift `appeared`).
    map_started: Option<f64>,
    /// Shown after Open System Settings fails.
    error: Option<&'static str>,
}

impl Onboarding {
    /// Open at launch until the welcome screen has been finished (Swift
    /// `didCompleteOnboarding`).
    #[must_use]
    pub fn new(preferences: &Preferences) -> Self {
        Self {
            is_open: !preferences.did_complete_onboarding,
            ..Self::default()
        }
    }

    /// Swift `presentOnboarding`: from the first page again.
    pub fn present(&mut self, preferences: &mut Preferences) {
        preferences.onboarding_page = OnboardingPage::Welcome;
        self.is_open = true;
        self.map_started = None;
        self.error = None;
    }

    /// Draws the welcome screen; `true` when the preferences changed and
    /// should be saved.
    pub fn show(&mut self, ctx: &egui::Context, preferences: &mut Preferences) -> bool {
        if !self.is_open {
            return false;
        }
        let page = if SHOWS_ACCESS_PAGE {
            preferences.onboarding_page
        } else {
            OnboardingPage::Welcome
        };
        let status = full_disk_access_status();
        let frame = egui::Frame::popup(&ctx.global_style()).inner_margin(egui::Margin::same(20));
        let mut next = egui::Modal::new(egui::Id::unique("onboarding"))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(WIDTH);
                // Swift's header: the app icon and name.
                ui.label(egui::RichText::new("Radix").strong());
                ui.add_space(12.0);
                let next = match page {
                    OnboardingPage::Welcome => self.welcome(ui),
                    OnboardingPage::Access => {
                        self.access(ui, status);
                        ui.add_space(20.0);
                        navigation(ui, status)
                    }
                };
                ui.add_space(4.0);
                next
            })
            .inner;
        // Swift's `.keyboardShortcut(.defaultAction)` on the primary button.
        if next.is_none() && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
        {
            next = Some(advance(page, status));
        }
        if page != OnboardingPage::Welcome {
            self.map_started = None;
        }

        match next {
            None => false,
            Some(Next::Page(page)) => {
                self.error = None;
                preferences.onboarding_page = page;
                true
            }
            Some(Next::OpenSettings) => {
                // TODO(M7): open System Settings > Privacy & Security > Full
                // Disk Access (Swift `prepareAndOpenFullDiskAccessSettings`),
                // then mark onboarding incomplete so it resumes here after
                // Quit & Reopen. Until then this is Swift's failure path.
                self.error = Some(SETTINGS_UNAVAILABLE);
                false
            }
            Some(Next::Finish) => {
                // Swift `completeOnboarding(startsTour: false)`.
                self.is_open = false;
                self.map_started = None;
                self.error = None;
                preferences.did_complete_onboarding = true;
                preferences.onboarding_page = OnboardingPage::Welcome;
                true
            }
        }
    }

    /// Swift `OnboardingFlowView.welcome`.
    fn welcome(&mut self, ui: &mut egui::Ui) -> Option<Next> {
        let now = ui.ctx().input(|input| input.time);
        let started = *self.map_started.get_or_insert(now);
        let progress = map_progress(now - started);
        if progress.iter().any(|ring| *ring < 1.0) {
            ui.ctx().request_repaint();
        }
        let mut next = None;
        ui.vertical_centered(|ui| {
            ui.add_space(8.0);
            paint_signature_map(ui, progress);
            ui.add_space(20.0);
            heading(
                ui,
                "Make space\nfor what matters.",
                "Explore your files visually, find the large ones, and decide what to keep.",
            );
            ui.add_space(20.0);
            if primary_button(ui, "Get Started", 126.0).clicked() {
                next = Some(advance(OnboardingPage::Welcome, full_disk_access_status()));
            }
            ui.add_space(16.0);
        });
        next
    }

    /// Swift `OnboardingFlowView.access`.
    fn access(&self, ui: &mut egui::Ui, status: FullDiskAccessStatus) {
        ui.vertical_centered(|ui| {
            ui.add_space(8.0);
            ui.label(egui::RichText::new("Full Disk Access").size(28.0).strong());
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(
                    "Let Radix scan protected folders for a more complete view of your disk.",
                )
                .weak(),
            );
            ui.add_space(12.0);
            if status == FullDiskAccessStatus::Granted {
                ui.label(
                    egui::RichText::new("✔ Full Disk Access is enabled.")
                        .color(egui::Color32::from_rgb(52, 199, 89)),
                );
            } else {
                ui.label("Enable Radix under Full Disk Access in System Settings.");
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("Choose Quit & Reopen if prompted.")
                        .small()
                        .weak(),
                );
                if status == FullDiskAccessStatus::Unknown {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("Full Disk Access could not be verified.").weak());
                }
            }
            if let Some(error) = self.error {
                ui.add_space(8.0);
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        });
    }
}

/// Swift `OnboardingFlowView.advance()`. The tour page is not ported, so
/// the flow finishes where Swift would move on to it.
const fn advance(page: OnboardingPage, status: FullDiskAccessStatus) -> Next {
    match page {
        OnboardingPage::Welcome if SHOWS_ACCESS_PAGE => Next::Page(OnboardingPage::Access),
        OnboardingPage::Welcome => Next::Finish,
        OnboardingPage::Access => match status {
            FullDiskAccessStatus::Granted => Next::Finish,
            FullDiskAccessStatus::NotGranted | FullDiskAccessStatus::Unknown => Next::OpenSettings,
        },
    }
}

/// Swift `OnboardingFlowView.navigation` for the access page.
fn navigation(ui: &mut egui::Ui, status: FullDiskAccessStatus) -> Option<Next> {
    let mut next = None;
    ui.horizontal(|ui| {
        if ui.button("Back").clicked() {
            next = Some(Next::Page(OnboardingPage::Welcome));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let granted = status == FullDiskAccessStatus::Granted;
            let title = if granted {
                "Continue"
            } else {
                "Open System Settings"
            };
            if primary_button(ui, title, 0.0).clicked() {
                next = Some(advance(OnboardingPage::Access, status));
            }
            // Swift moves on to the tour page here.
            if !granted && ui.button("Skip for Now").clicked() {
                next = Some(Next::Finish);
            }
        });
    });
    next
}

/// Swift's `.borderedProminent` primary action.
fn primary_button(ui: &mut egui::Ui, title: &str, min_width: f32) -> egui::Response {
    let fill = ui.visuals().selection.bg_fill;
    let text = egui::RichText::new(title).strong().color(egui::Color32::WHITE);
    ui.add(
        egui::Button::new(text)
            .fill(fill)
            .min_size(egui::vec2(min_width, 28.0)),
    )
}

/// Swift `OnboardingFlowView.heading(_:description:)`.
fn heading(ui: &mut egui::Ui, title: &str, description: &str) {
    ui.label(egui::RichText::new(title).size(28.0).strong());
    ui.add_space(12.0);
    ui.label(egui::RichText::new(description).weak());
}

/// One ring segment of the decorative map (Swift `SignatureMapView.Sector`).
#[derive(Clone, Copy, Debug)]
struct Sector {
    ring: usize,
    /// Degrees, clockwise from the right.
    start: f32,
    end: f32,
    /// Fractions of the map's radius.
    inner: f32,
    outer: f32,
    color: egui::Color32,
    opacity: f32,
}

/// Swift `SignatureMapView.sectors`.
fn sectors() -> Vec<Sector> {
    const COLORS: [egui::Color32; 3] = [
        egui::Color32::from_rgb(84, 176, 186),
        egui::Color32::from_rgb(92, 140, 212),
        egui::Color32::from_rgb(143, 120, 212),
    ];
    const SPANS: [f32; 3] = [153.0, 122.0, 85.0];
    const CHILD_OPACITY: [f32; 3] = [0.78, 0.86, 0.94];
    const GAP: f32 = 0.8;
    let subdivisions: [&[f32]; 3] = [&[0.48, 0.27, 0.25], &[0.24, 0.45, 0.31], &[0.61, 0.39]];
    let mut result = Vec::new();
    let mut start = -120.0_f32;
    for (branch, ((span, color), fractions)) in SPANS.into_iter().zip(COLORS).zip(subdivisions).enumerate() {
        let end = start + span;
        result.push(Sector {
            ring: 0,
            start: start + GAP,
            end: end - GAP,
            inner: 0.34,
            outer: 0.51,
            color,
            opacity: 1.0,
        });
        let mut child_start = start;
        for (index, (fraction, opacity)) in fractions.iter().zip(CHILD_OPACITY).enumerate() {
            let child_end = child_start + span * fraction;
            result.push(Sector {
                ring: 1,
                start: child_start + GAP,
                end: child_end - GAP,
                inner: 0.53,
                outer: 0.7,
                color,
                opacity,
            });
            if index != 1 || branch == 0 {
                let middle = child_start + (child_end - child_start) * 0.58;
                result.push(Sector {
                    ring: 2,
                    start: child_start + GAP,
                    end: middle - GAP,
                    inner: 0.72,
                    outer: 0.86,
                    color,
                    opacity: 0.55,
                });
                result.push(Sector {
                    ring: 2,
                    start: middle + GAP,
                    end: child_end - GAP,
                    inner: 0.72,
                    outer: if index == 0 { 0.95 } else { 0.86 },
                    color,
                    opacity: 0.75,
                });
            }
            child_start = child_end;
        }
        start = end;
    }
    result
}

/// How far each ring has appeared, 0–1, `elapsed` seconds after the map
/// was first shown: Swift's 0.7 s ease-out after a 40 ms pause, each ring
/// 0.1 s after the one inside it.
#[allow(clippy::cast_possible_truncation)] // Seconds since the map appeared.
fn map_progress(elapsed: f64) -> [f32; 3] {
    let elapsed = elapsed as f32;
    let mut progress = [0.0; 3];
    for (ring, delay) in progress.iter_mut().zip([0.04_f32, 0.14, 0.24]) {
        let linear = ((elapsed - delay) / 0.7).clamp(0.0, 1.0);
        *ring = egui::emath::easing::cubic_out(linear);
    }
    progress
}

/// Swift `SignatureMapView`: three rings of sectors that scale, turn and
/// fade in, ring by ring.
fn paint_signature_map(ui: &mut egui::Ui, progress: [f32; 3]) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(MAP_SIZE, MAP_SIZE), egui::Sense::hover());
    let center = rect.center();
    let mut mesh = egui::Mesh::default();
    for sector in sectors() {
        let appeared = progress.get(sector.ring).copied().unwrap_or(1.0);
        if appeared <= 0.0 {
            continue;
        }
        let radius = MAP_SIZE / 2.0 * (0.68 + 0.32 * appeared);
        let rotation = -18.0 * (1.0 - appeared);
        let color = sector.color.gamma_multiply(sector.opacity * appeared);
        add_sector(&mut mesh, center, radius, rotation, &sector, color);
    }
    ui.painter().add(mesh);
}

/// Adds an annular sector to `mesh` as a triangle strip.
fn add_sector(
    mesh: &mut egui::Mesh,
    center: egui::Pos2,
    radius: f32,
    rotation: f32,
    sector: &Sector,
    color: egui::Color32,
) {
    const STEPS: u16 = 32;
    let Ok(base) = u32::try_from(mesh.vertices.len()) else {
        return;
    };
    for step in 0..=STEPS {
        let fraction = f32::from(step) / f32::from(STEPS);
        let degrees = sector.start + (sector.end - sector.start) * fraction + rotation;
        let direction = egui::Vec2::angled(degrees.to_radians());
        mesh.colored_vertex(center + direction * radius * sector.outer, color);
        mesh.colored_vertex(center + direction * radius * sector.inner, color);
    }
    for step in 0..u32::from(STEPS) {
        let index = base + step * 2;
        mesh.add_triangle(index, index + 1, index + 2);
        mesh.add_triangle(index + 1, index + 3, index + 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_map_has_swifts_sectors() {
        let sectors = sectors();
        // 3 branches; 8 children; ring 2 skips the middle child of the
        // second and third branches.
        assert_eq!(sectors.iter().filter(|s| s.ring == 0).count(), 3);
        assert_eq!(sectors.iter().filter(|s| s.ring == 1).count(), 8);
        assert_eq!(sectors.iter().filter(|s| s.ring == 2).count(), 12);
        assert!((sectors[0].start - (-119.2)).abs() < 1e-4);
        assert!(sectors.iter().all(|s| s.start < s.end && s.inner < s.outer));
    }

    #[test]
    fn rings_appear_one_after_another() {
        assert_eq!(map_progress(0.0), [0.0; 3]);
        let midway = map_progress(0.3);
        assert!(midway[0] > midway[1] && midway[1] > midway[2]);
        assert_eq!(map_progress(2.0), [1.0; 3]);
    }

    #[test]
    fn the_flow_finishes_where_the_tour_page_would_start() {
        let expected = if SHOWS_ACCESS_PAGE {
            Next::Page(OnboardingPage::Access)
        } else {
            Next::Finish
        };
        assert_eq!(
            advance(OnboardingPage::Welcome, FullDiskAccessStatus::Unknown),
            expected
        );
        assert_eq!(
            advance(OnboardingPage::Access, FullDiskAccessStatus::Granted),
            Next::Finish
        );
        assert_eq!(
            advance(OnboardingPage::Access, FullDiskAccessStatus::NotGranted),
            Next::OpenSettings
        );
    }

    #[test]
    fn it_opens_until_finished() {
        let mut preferences = Preferences::default();
        assert!(Onboarding::new(&preferences).is_open);
        preferences.did_complete_onboarding = true;
        let mut onboarding = Onboarding::new(&preferences);
        assert!(!onboarding.is_open);
        preferences.onboarding_page = OnboardingPage::Access;
        onboarding.present(&mut preferences);
        assert!(onboarding.is_open);
        assert_eq!(preferences.onboarding_page, OnboardingPage::Welcome);
    }
}
