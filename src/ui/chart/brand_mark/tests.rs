use super::*;

#[test]
fn the_ink_reads_against_the_corner_it_stands_on() {
    assert_eq!(ink_on(Color32::BLACK), Color32::from_rgb(0xf4, 0xf6, 0xf8));
    assert_eq!(ink_on(Color32::WHITE), Color32::from_rgb(0x14, 0x17, 0x1c));
}
