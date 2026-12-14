//! Placing the tags on a price axis so none hides another or the last price: the tests of
//! [`axis_tags`](super::axis_tags).

use super::axis_tags::{TagBand, spread};
use eframe::egui::{Color32, Pos2, Rect};

const HALF: f32 = 9.0;

fn plot(height: f32) -> Rect {
    Rect::from_min_max(Pos2::ZERO, Pos2::new(400.0, height))
}

fn place(ys: &[f32], plot: Rect, band: Option<TagBand>) -> Vec<f32> {
    let tags = ys
        .iter()
        .map(|y| (*y, Color32::GRAY, String::new()))
        .collect();
    spread(tags, HALF, plot, band)
        .into_iter()
        .map(|tag| tag.0)
        .collect()
}

fn clear_of(placed: &[f32], band: TagBand) {
    for y in placed {
        assert!(
            y + HALF <= band.top || y - HALF >= band.bottom,
            "a tag at {y} overlaps the band {band:?}"
        );
    }
}

fn apart(placed: &[f32]) {
    let mut sorted = placed.to_vec();
    sorted.sort_by(f32::total_cmp);
    for pair in sorted.windows(2) {
        assert!(pair[1] - pair[0] >= 2.0 * HALF + 1.0 - 1e-3, "{sorted:?}");
    }
}

fn inside(placed: &[f32], plot: Rect) {
    for y in placed {
        assert!(*y >= plot.top() + HALF && *y <= plot.bottom() - HALF, "{y}");
    }
}

#[test]
fn tags_keep_clear_of_the_two_row_tag_on_both_sides() {
    let band = TagBand {
        top: 100.0,
        bottom: 131.0,
        left: 0.0,
    };
    let placed = place(&[95.0, 105.0, 118.0, 130.0, 140.0], plot(400.0), Some(band));
    clear_of(&placed, band);
    apart(&placed);
    assert_eq!(placed.iter().filter(|y| **y < band.top).count(), 2);
}

#[test]
fn a_tag_the_bottom_edge_leaves_no_room_for_goes_above_instead_of_into_the_tag() {
    // The last price is near the bottom: its countdown row went above the price, so the
    // tag ends at the plot's bottom and a tag that was below it has nowhere to stand there.
    let plot = plot(200.0);
    let band = TagBand {
        top: 150.0,
        bottom: 181.0,
        left: 0.0,
    };
    for ys in [&[185.0][..], &[185.0, 190.0, 195.0][..]] {
        let placed = place(ys, plot, Some(band));
        assert_eq!(placed.len(), ys.len());
        clear_of(&placed, band);
        apart(&placed);
        inside(&placed, plot);
    }
}

#[test]
fn a_tag_the_top_edge_leaves_no_room_for_goes_below() {
    let plot = plot(200.0);
    let band = TagBand {
        top: 10.0,
        bottom: 41.0,
        left: 0.0,
    };
    let placed = place(&[5.0, 12.0, 30.0], plot, Some(band));
    clear_of(&placed, band);
    apart(&placed);
    inside(&placed, plot);
}

#[test]
fn more_tags_than_the_axis_holds_overlap_inside_the_plot_without_panicking() {
    let plot = plot(60.0);
    let band = TagBand {
        top: 20.0,
        bottom: 50.0,
        left: 0.0,
    };
    let placed = place(&[10.0, 30.0, 55.0], plot, Some(band));
    assert_eq!(placed.len(), 3);
    for y in &placed {
        assert!(*y >= plot.top() && *y <= plot.bottom());
    }
}

#[test]
fn tags_with_nothing_to_avoid_are_left_where_they_are_and_keep_their_spacing_at_an_edge() {
    assert_eq!(place(&[50.0, 100.0], plot(400.0), None), [50.0, 100.0]);
    let piled = place(&[395.0, 396.0, 397.0], plot(400.0), None);
    apart(&piled);
    inside(&piled, plot(400.0));
}
