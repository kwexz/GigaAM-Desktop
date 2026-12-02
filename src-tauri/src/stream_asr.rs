use anyhow::{Context, Result, ensure};
use ndarray::{Axis, s};
use ort::{
    session::Session,
    value::{DynValue, Tensor},
};
use std::path::Path;

pub const HOP: usize = 5120;
pub const PACKET: usize = HOP + 160;

pub struct StreamAsr {
    frontend: Session,
    encoder: Session,
    decoder: Session,
    joint: Session,
    pieces: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the verified streaming bundle"]
    fn streaming_bundle_emits_before_end_and_keeps_track_state_separate() -> Result<()> {
        let directory = std::env::var("GIGAAM_STREAM_TEST_DIR")?;
        let mut model = StreamAsr::load(Path::new(&directory))?;
        let mut speech = model.state(0)?;
        let mut silence = model.state(0)?;
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/besarab-clean.wav");
        let mut reader = hound::WavReader::open(fixture)?;
        let audio: Vec<_> = reader
            .samples::<i16>()
            .take(32_000)
            .map(|s| s.map(|x| x as f32 / 32768.0))
            .collect::<std::result::Result<_, _>>()?;
        for offset in (0..audio.len() - PACKET).step_by(HOP) {
            model.feed(&mut speech, &audio[offset..offset + PACKET])?;
            model.feed(&mut silence, &[0.0; PACKET])?;
        }
        assert!(
            speech.text.to_lowercase().contains("привет"),
            "Unexpected draft: {}",
            speech.text
        );
        assert!(silence.text.trim().is_empty());
        Ok(())
    }
}

pub struct StreamState {
    front: Vec<DynValue>,
    cache: Vec<DynValue>,
    position: DynValue,
    valid: DynValue,
    predictor: Vec<DynValue>,
    pub text: String,
    draft_pieces: std::collections::VecDeque<(usize, usize)>,
    pub cursor: usize,
}

fn scalar(value: i64) -> Result<DynValue> {
    Ok(Tensor::from_array(([1], vec![value]))?.into_dyn())
}

fn zeros(shape: &[usize]) -> Result<DynValue> {
    Ok(Tensor::from_array((shape.to_vec(), vec![0f32; shape.iter().product()]))?.into_dyn())
}

impl StreamAsr {
    pub fn load(dir: &Path) -> Result<Self> {
        ensure!(
            crate::model_manager::stream_verified(dir),
            "Streaming model is not verified"
        );
        fn session(dir: &Path, name: &str) -> Result<Session> {
            Ok(Session::builder()?
                .with_intra_threads(2)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?
                .commit_from_file(dir.join(name))?)
        }
        let pieces = std::fs::read_to_string(dir.join("pieces.txt"))?
            .lines()
            .map(|p| p.replace('▁', " "))
            .collect::<Vec<_>>();
        ensure!(pieces.len() == 1024, "Invalid streaming vocabulary");
        Ok(Self {
            frontend: session(dir, "frontend.onnx")?,
            encoder: session(dir, "step.onnx")?,
            decoder: session(dir, "decoder.onnx")?,
            joint: session(dir, "joint.onnx")?,
            pieces,
        })
    }

    pub fn state(&mut self, cursor: usize) -> Result<StreamState> {
        let front = [
            [1, 1, 2, 64],
            [1, 16, 1, 64],
            [1, 32, 1, 31],
            [1, 64, 2, 15],
        ]
        .iter()
        .map(|shape| zeros(shape))
        .collect::<Result<_>>()?;
        let cache = (0..54)
            .map(|i| {
                if (16..38).contains(&i) {
                    zeros(&[1, 16, 1024])
                } else if i % 4 == if i < 16 { 3 } else { 1 } {
                    zeros(&[1, 768, 2])
                } else {
                    zeros(&[1, 32, 768])
                }
            })
            .collect::<Result<_>>()?;
        let predictor = self.predict(1024, &zeros(&[1, 1, 320])?, &zeros(&[1, 1, 320])?)?;
        Ok(StreamState {
            front,
            cache,
            position: scalar(0)?,
            valid: scalar(0)?,
            predictor,
            text: String::new(),
            cursor,
            draft_pieces: Default::default(),
        })
    }

    fn predict(&mut self, token: i64, hidden: &DynValue, cell: &DynValue) -> Result<Vec<DynValue>> {
        let token = Tensor::from_array(([1, 1], vec![token]))?.into_dyn();
        let mut out = self
            .decoder
            .run(vec![("x", &token), ("hi", hidden), ("ci", cell)])?;
        let prediction = out["dec"]
            .try_extract_array::<f32>()?
            .permuted_axes(vec![0, 2, 1])
            .as_standard_layout()
            .to_owned();
        Ok(vec![
            Tensor::from_array(prediction)?.into_dyn(),
            out.remove("ho").context("missing ho")?,
            out.remove("co").context("missing co")?,
        ])
    }

    pub fn advance(
        &mut self,
        state: &mut StreamState,
        scanner: &crate::pipeline::LiveScanner,
        stopping: bool,
    ) -> Result<bool> {
        let base = (scanner.abs0_seconds() * 16000.0).round() as usize;
        if state.cursor < base {
            *state = self.state(base)?;
        }
        let before = state.text.len();
        let samples = scanner.samples_16k();
        loop {
            let offset = state.cursor - base;
            let Some(tail) = samples.get(offset..) else {
                break;
            };
            if tail.len() >= PACKET {
                self.feed(state, &tail[..PACKET])?;
            } else {
                if stopping && tail.len() > 160 {
                    let mut padded = tail.to_vec();
                    padded.resize((tail.len().div_ceil(160) * 160).max(320), 0.0);
                    self.feed(state, &padded)?;
                }
                break;
            }
        }
        let changed = before != state.text.len();
        Ok(changed)
    }

    fn feed(&mut self, state: &mut StreamState, audio: &[f32]) -> Result<()> {
        let mel = crate::pipeline::log_mel_features(audio)?;
        let lengths = scalar(mel.len_of(Axis(2)) as i64)?;
        let mut padded = ndarray::Array3::<f32>::zeros((1, 64, 32));
        padded
            .slice_mut(s![.., .., ..mel.len_of(Axis(2))])
            .assign(&mel);
        let features = Tensor::from_array(padded)?.into_dyn();
        let mut inputs = vec![
            ("features".to_string(), &features),
            ("feature_lengths".into(), &lengths),
        ];
        inputs.extend(
            state
                .front
                .iter()
                .enumerate()
                .map(|(i, v)| (format!("front_{i}"), v)),
        );
        let mut front = self.frontend.run(inputs)?;
        let context = scalar(8)?;
        let mut inputs = vec![
            ("features".to_string(), &front["pre_encoded"]),
            ("feature_lengths".into(), &front["encoded_lengths"]),
            ("context_frames".into(), &context),
            ("position".into(), &state.position),
            ("cache_valid".into(), &state.valid),
        ];
        inputs.extend(
            state
                .cache
                .iter()
                .enumerate()
                .map(|(i, v)| (format!("cache_{i}"), v)),
        );
        let mut out = self.encoder.run(inputs)?;
        let count = out["encoded_lengths"].try_extract_tensor::<i64>()?.1[0] as usize;
        let encoded = out.remove("encoded").context("missing encoder output")?;
        state.position = out
            .remove("next_position")
            .context("missing encoder position")?;
        state.valid = out
            .remove("next_cache_valid")
            .context("missing cache length")?;
        state.cache = (0..54)
            .map(|i| {
                out.remove(format!("next_cache_{i}"))
                    .context("missing encoder cache")
            })
            .collect::<Result<_>>()?;
        state.front = (0..4)
            .map(|i| {
                front
                    .remove(format!("next_front_{i}"))
                    .context("missing frontend cache")
            })
            .collect::<Result<_>>()?;
        drop(out);
        drop(front);
        let encoded = encoded
            .try_extract_array::<f32>()?
            .into_dimensionality::<ndarray::Ix3>()?;
        ensure!(count <= encoded.len_of(Axis(2)), "Invalid encoder length");
        for frame in 0..count {
            let sample = state.cursor + frame * 640;
            let frame = Tensor::from_array(
                encoded
                    .slice(s![.., .., frame..frame + 1])
                    .as_standard_layout()
                    .to_owned(),
            )?
            .into_dyn();
            for _ in 0..10 {
                let out = self
                    .joint
                    .run(vec![("enc", &frame), ("dec", &state.predictor[0])])?;
                let (_, logits) = out["joint"].try_extract_tensor::<f32>()?;
                ensure!(logits.len() == 1025, "Invalid RNN-T logits");
                let token = logits
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1.total_cmp(b.1))
                    .context("empty logits")?
                    .0;
                drop(out);
                if token == 1024 {
                    break;
                }
                state.text.push_str(&self.pieces[token]);
                state.draft_pieces.push_back((sample, self.pieces[token].len()));
                state.predictor =
                    self.predict(token as i64, &state.predictor[1], &state.predictor[2])?;
            }
        }
        state.cursor += HOP;
        Ok(())
    }
}

impl StreamState {
    pub fn discard_draft_before(&mut self, seconds: f64) {
        let boundary = (seconds * 16000.0).round() as usize;
        let mut bytes = 0;
        while self.draft_pieces.front().is_some_and(|(sample, _)| *sample < boundary) {
            if let Some((_, len)) = self.draft_pieces.pop_front() {
                bytes += len;
            }
        }
        self.text.drain(..bytes);
    }
}
