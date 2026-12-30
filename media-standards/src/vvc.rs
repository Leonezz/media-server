// Annex A.2 reserves every unlisted code within the seven- and eight-bit
// spaces. Keep the wire values intact even when the profile or level is reserved.
wire_codec::value_table! {
    /// Seven-bit general profile codes in VVC profile, tier and level signalling.
    pub VvcProfileIdc, "vvc.general_profile_idc", crate::H266_V4, "Annex A.3",
    [
        (Exact(0), Reserved, "Reserved", "Reserved for future profiles."),
        (Exact(1), Assigned, "Main 10", "Single layer, up to 10 bits per sample and 4:2:0 chroma."),
        (Exact(2), Assigned, "Main 12", "Single layer, up to 12 bits per sample and 4:2:0 chroma."),
        (Range(3, 9), Reserved, "Reserved", "Reserved for future profiles."),
        (Exact(10), Assigned, "Main 12 Intra", "IRAP or zero-recovery GDR pictures, up to 12 bits per sample and 4:2:0 chroma."),
        (Range(11, 16), Reserved, "Reserved", "Reserved for future profiles."),
        (Exact(17), Assigned, "Multilayer Main 10", "Multiple layers permitted, up to 10 bits per sample and 4:2:0 chroma."),
        (Range(18, 32), Reserved, "Reserved", "Reserved for future profiles."),
        (Exact(33), Assigned, "Main 10 4:4:4", "Single layer, up to 10 bits per sample and 4:4:4 chroma."),
        (Exact(34), Assigned, "Main 12 4:4:4", "Single layer, up to 12 bits per sample and 4:4:4 chroma."),
        (Exact(35), Assigned, "Main 16 4:4:4", "Single layer, up to 16 bits per sample and 4:4:4 chroma."),
        (Range(36, 41), Reserved, "Reserved", "Reserved for future profiles."),
        (Exact(42), Assigned, "Main 12 4:4:4 Intra", "IRAP or zero-recovery GDR pictures, up to 12 bits per sample and 4:4:4 chroma."),
        (Exact(43), Assigned, "Main 16 4:4:4 Intra", "IRAP or zero-recovery GDR pictures, up to 16 bits per sample and 4:4:4 chroma."),
        (Range(44, 48), Reserved, "Reserved", "Reserved for future profiles."),
        (Exact(49), Assigned, "Multilayer Main 10 4:4:4", "Multiple layers permitted, up to 10 bits per sample and 4:4:4 chroma."),
        (Range(50, 64), Reserved, "Reserved", "Reserved for future profiles."),
        (Exact(65), Assigned, "Main 10 Still Picture", "One picture, up to 10 bits per sample and 4:2:0 chroma."),
        (Exact(66), Assigned, "Main 12 Still Picture", "One picture, up to 12 bits per sample and 4:2:0 chroma."),
        (Range(67, 96), Reserved, "Reserved", "Reserved for future profiles."),
        (Exact(97), Assigned, "Main 10 4:4:4 Still Picture", "One picture, up to 10 bits per sample and 4:4:4 chroma."),
        (Exact(98), Assigned, "Main 12 4:4:4 Still Picture", "One picture, up to 12 bits per sample and 4:4:4 chroma."),
        (Exact(99), Assigned, "Main 16 4:4:4 Still Picture", "One picture, up to 16 bits per sample and 4:4:4 chroma."),
        (Range(100, 127), Reserved, "Reserved", "Reserved for future profiles."),
    ]
}

wire_codec::value_table! {
    /// Eight-bit level codes shared by the highest and lower VVC temporal sublayers.
    pub VvcLevelIdc, "vvc.level_idc", crate::H266_V4, "Table A.2",
    [
        (Range(0, 15), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(16), Assigned, "Level 1.0", "Main tier only, up to 36 864 luma samples per picture."),
        (Range(17, 31), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(32), Assigned, "Level 2.0", "Main tier only, up to 122 880 luma samples per picture."),
        (Range(33, 34), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(35), Assigned, "Level 2.1", "Main tier only, up to 245 760 luma samples per picture."),
        (Range(36, 47), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(48), Assigned, "Level 3.0", "Main tier only, up to 552 960 luma samples per picture."),
        (Range(49, 50), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(51), Assigned, "Level 3.1", "Main tier only, up to 983 040 luma samples per picture."),
        (Range(52, 63), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(64), Assigned, "Level 4.0", "Main or High tier, up to 2 228 224 luma samples per picture."),
        (Range(65, 66), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(67), Assigned, "Level 4.1", "Main or High tier, up to 2 228 224 luma samples per picture."),
        (Range(68, 79), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(80), Assigned, "Level 5.0", "Main or High tier, up to 8 912 896 luma samples per picture."),
        (Range(81, 82), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(83), Assigned, "Level 5.1", "Main or High tier, up to 8 912 896 luma samples per picture."),
        (Range(84, 85), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(86), Assigned, "Level 5.2", "Main or High tier, up to 8 912 896 luma samples per picture."),
        (Range(87, 95), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(96), Assigned, "Level 6.0", "Main or High tier, up to 35 651 584 luma samples per picture."),
        (Range(97, 98), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(99), Assigned, "Level 6.1", "Main or High tier, up to 35 651 584 luma samples per picture."),
        (Range(100, 101), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(102), Assigned, "Level 6.2", "Main or High tier, up to 35 651 584 luma samples per picture."),
        (Range(103, 104), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(105), Assigned, "Level 6.3", "Main or High tier, up to 80 216 064 luma samples per picture."),
        (Range(106, 254), Reserved, "Reserved", "Reserved for future levels."),
        (Exact(255), Assigned, "Level 15.5", "No general tier or level limits. The tier flag shall be one and is ignored by decoders."),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{InspectValues, RefRole, ValueStatus};

    #[test]
    fn annex_a_assignments_cover_each_wire_width_without_extending_past_it() {
        let profiles = VvcProfileIdc::TABLE;
        let levels = VvcLevelIdc::TABLE;
        for (table, clause, limit, assigned) in [
            (
                profiles,
                "Annex A.3",
                128,
                [1, 2, 10, 17, 33, 34, 35, 42, 43, 49, 65, 66, 97, 98, 99],
            ),
            (
                levels,
                "Table A.2",
                256,
                [
                    16, 32, 35, 48, 51, 64, 67, 80, 83, 86, 96, 99, 102, 105, 255,
                ],
            ),
        ] {
            assert_eq!(
                table.refs,
                [crate::H266_V4.reference(RefRole::ValueTable, Some(clause))]
            );
            for code in 0..limit {
                let expected = if assigned.contains(&code) {
                    ValueStatus::Assigned
                } else {
                    ValueStatus::Reserved
                };
                assert_eq!(
                    table.lookup(code).unwrap().status,
                    expected,
                    "{} {code}",
                    table.name
                );
            }
            assert!(table.lookup(limit).is_none());
        }
        assert_eq!(profiles.lookup(17).unwrap().label, "Multilayer Main 10");
        assert_eq!(
            profiles.lookup(99).unwrap().label,
            "Main 16 4:4:4 Still Picture"
        );
        assert_eq!(levels.lookup(105).unwrap().label, "Level 6.3");
        assert_eq!(levels.lookup(255).unwrap().label, "Level 15.5");
    }
}
