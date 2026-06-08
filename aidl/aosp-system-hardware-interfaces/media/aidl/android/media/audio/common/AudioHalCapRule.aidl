// Auto-patched by audioclient-rs/build.rs - the real AudioHalCapRule is recursive
// (nestedRules: AudioHalCapRule[]), which rsbinder-aidl can't derive. It's an
// audio-HAL config type not used on the createTrack path; stubbed non-recursive so
// the type closure compiles.
package android.media.audio.common;
@VintfStability
parcelable AudioHalCapRule {
    @VintfStability enum CompoundRule { INVALID = 0, ANY, ALL, }
    @VintfStability enum MatchingRule { INVALID = -1, IS = 0, IS_NOT, INCLUDES, EXCLUDES, }
    CompoundRule compoundRule = CompoundRule.INVALID;
}
