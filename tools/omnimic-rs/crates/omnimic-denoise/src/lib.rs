//! Noise suppression for OmniMic.

#[cfg(test)]
mod tests {
    #[test]
    fn denoise_dependencies_link() {
        let _state = nnnoiseless::DenoiseState::new();
        let _params = df::tract::DfParams::default();
        assert!(hound::WavReader::new(&b""[..]).is_err());
    }
}
