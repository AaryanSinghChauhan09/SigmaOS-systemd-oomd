// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

use systemd_oomd::parse_pressure;

#[test]
fn parse_pressure_extracts_psi_averages() {
    // Arrange
    let psi = "some avg10=1.25 avg60=0.50 avg300=0.10 total=12345\nfull avg10=0.25 avg60=0.10 avg300=0.05 total=4567\n";

    // Act
    let parsed = parse_pressure(psi).expect("parse psi line");

    // Assert
    assert!((parsed.some_avg10 - 1.25).abs() < 0.001);
    assert_eq!(parsed.some_total, 12345);
}
