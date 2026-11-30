
use bb_d3d12::argguard::cost_of;
use bb_d3d12::draw::{FogComposite, fog_composite_mode_of};
use bb_d3d12::signature::IndirectKind;

#[test]
fn fog_composite_switches() {
    assert_eq!(fog_composite_mode_of(None, None), FogComposite::Refuse);
    assert_eq!(fog_composite_mode_of(None, Some("1")), FogComposite::Run);
    assert_eq!(fog_composite_mode_of(None, Some("0")), FogComposite::Refuse);
    assert_eq!(fog_composite_mode_of(Some("gate"), None), FogComposite::Gate);
    assert_eq!(fog_composite_mode_of(Some(" gate "), Some("1")), FogComposite::Gate);
    assert_eq!(fog_composite_mode_of(Some("run"), None), FogComposite::Run);
    assert_eq!(fog_composite_mode_of(Some("refuse"), Some("1")), FogComposite::Refuse);
    assert_eq!(fog_composite_mode_of(Some("other"), None), FogComposite::Refuse);
}

#[test]
fn write_frames_for_the_gate() {
    let fake = 0x7fff_0000_1230usize;
    let frame = bb_d3d12::present::PRESENTS.load(std::sync::atomic::Ordering::Relaxed) + 1;
    assert!(!bb_d3d12::aliasfill::written_in_frame_or_last(fake, frame));
    bb_d3d12::aliasfill::note_write(fake);
    assert!(bb_d3d12::aliasfill::written_in_frame_or_last(fake, frame));
    assert!(bb_d3d12::aliasfill::written_in_frame_or_last(fake, frame + 1));
    assert!(!bb_d3d12::aliasfill::written_in_frame_or_last(fake, frame + 2));
    bb_d3d12::aliasfill::forget(fake);
    assert!(!bb_d3d12::aliasfill::written_in_frame_or_last(fake, frame));
}

#[test]
fn cost_model() {
    use IndirectKind::*;
    assert_eq!(cost_of(Draw, &[3, 1, 0, 0]), 3);
    assert_eq!(cost_of(DrawIndexed, &[60, 15_178, 0, 0, 0]), 910_680);
    assert_eq!(cost_of(Draw, &[9_000, 8_000, 0, 0]), 0, "over INDIRECT_WORK_MAX: refused, charges nothing");
    assert_eq!(cost_of(Mesh, &[1_000, 1, 1]), 128_000);
    assert_eq!(cost_of(Mesh, &[1_000, 0, 1]), 0);
    assert_eq!(cost_of(Mesh, &[65_536, 1, 1]), 0);
    assert_eq!(cost_of(Dispatch, &[80, 45, 1]), 80 * 45 * 64);
    assert_eq!(cost_of(Dispatch, &[u32::MAX, 1, 1]), 0);
    assert!(4 * cost_of(Draw, &[1 << 13, 1 << 13, 0, 0]) <= bb_d3d12::argguard::budget() as u64);
}
