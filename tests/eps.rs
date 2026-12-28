#[test]
fn reads_procedures_units_and_curves() {
    let src = b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 0 0 144 144\n/m {moveto} bind def /l /lineto load def\n\
        10 10 m 82 10 l 82 82 l 10 82 l closepath gsave fill grestore stroke\nnewpath 100 100 20 0 360 arc closepath stroke\n";
    let i = putiacnc_core::eps::import(src).unwrap();
    assert_eq!(i.loops.len(), 2);
    assert!((i.width_mm - 50.8).abs() < 0.01);
    let x: Vec<i64> = i.loops[0].pts.iter().step_by(2).copied().collect();
    assert!((x.iter().max().unwrap() - x.iter().min().unwrap() - 25400).abs() < 5);
    assert!(putiacnc_core::eps::import(b"hello").is_err());
}

#[test]
fn reads_an_illustrator_page_without_running_its_prolog() {
    let src = b"%!PS-Adobe-3.1 EPSF-3.0\r\n%%BoundingBox: 0 0 100 100\r\n%%BeginResource: procset Adobe_AGM_Core 2.0 0\r\n/mo {whatever} def\r\n%%EndPageSetup\r\n1 -1 scale 0 -100 translate\rnp 0 0 mo 0 100 li 100 100 li cp clp\r10 10 mo 40 10 li 40 40 li cp f\r%%PageTrailer\r\n";
    let i = putiacnc_core::eps::import(src).unwrap();
    assert_eq!(i.loops.len(), 1);
}
