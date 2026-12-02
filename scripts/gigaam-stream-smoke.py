"""CPU experiment for the Tdhdcd dynamic-context RNN-T ONNX bundle."""

import argparse
import json
from pathlib import Path
import time

import numpy as np
import onnxruntime as ort
import soundfile as sf
import torch
import torch.nn.functional as F
import torchaudio


def load(bundle):
    torch.set_num_threads(2)
    options = ort.SessionOptions()
    options.intra_op_num_threads = 2
    options.inter_op_num_threads = 1
    frontend, step, decoder, joint = [
        ort.InferenceSession(str(bundle / f'{name}.onnx'), options, providers=['CPUExecutionProvider'])
        for name in ('frontend', 'step', 'decoder', 'joint')
    ]
    pieces = (bundle / 'pieces.txt').read_text(encoding='utf-8').splitlines()
    mel = torchaudio.transforms.MelSpectrogram(sample_rate=16000, n_fft=320, hop_length=160,
                                               n_mels=64, center=False, mel_scale='htk')
    return frontend, step, decoder, joint, pieces, mel


def decode(model, audio, context_ms, observe=None):
    frontend, step, decoder, joint, pieces, mel = model
    blank = len(pieces)
    rate = 16000
    front_state = {i.name: np.zeros(i.shape, np.float32) for i in frontend.get_inputs()[2:]}
    encoder_state = {i.name: np.zeros(i.shape, np.float32) for i in step.get_inputs()[5:]}
    position = valid = np.zeros(1, np.int64)
    predictor_state = [np.zeros((1, 1, 320), np.float32) for _ in range(2)]

    def predict(token, state):
        prediction, hidden, cell = decoder.run(None, {'x': np.array([[token]], np.int64),
                                                        'hi': state[0], 'ci': state[1]})
        return prediction.transpose(0, 2, 1), [hidden, cell]

    prediction, predictor_state = predict(blank, predictor_state)
    context = np.array([context_ms // 40], np.int64)
    frames_per_packet = context_ms // 10
    samples_per_packet = frames_per_packet * 160
    emitted = []
    timings = []
    first_audio_ms = None
    tail_tokens = 0
    # Each packet includes one hop of overlap for the non-centered 320-point STFT.
    for offset in range(0, len(audio) - 319, samples_per_packet):
        start = time.perf_counter()
        packet = audio[offset:offset + samples_per_packet + 160]
        features = mel(torch.from_numpy(packet)[None]).clamp_(1e-9, 1e9).log()
        frames = features.shape[2]
        final = frames < frames_per_packet
        features = F.pad(features, (0, frames_per_packet - frames)).numpy()
        encoded, lengths, *front = frontend.run(None, {'features': features,
            'feature_lengths': np.array([frames], np.int64), **front_state})
        front_state = dict(zip(front_state, front, strict=True))
        encoded, lengths, position, valid, *state = step.run(None, {'features': encoded,
            'feature_lengths': lengths, 'context_frames': context, 'position': position,
            'cache_valid': valid, **encoder_state})
        encoder_state = dict(zip(encoder_state, state, strict=True))
        previous_count = len(emitted)
        for frame in range(int(lengths[0])):
            for _ in range(10):
                logits, = joint.run(None, {'enc': encoded[:, :, frame:frame + 1], 'dec': prediction})
                token = int(logits.argmax())
                if token == blank:
                    break
                emitted.append(pieces[token])
                prediction, predictor_state = predict(token, predictor_state)
        timings.append((time.perf_counter() - start) * 1000)
        if observe is not None and not final:
            observe(offset + len(packet), ''.join(emitted).replace('▁', ' ').strip())
        if emitted and first_audio_ms is None:
            first_audio_ms = (offset + len(packet)) / rate * 1000
        if final:
            tail_tokens = len(emitted) - previous_count
    return {'context_ms': context_ms, 'packets': len(timings), 'first_token_audio_ms': first_audio_ms,
                      'step_p95_ms': float(np.percentile(timings, 95)),
                      'rtf': sum(timings) / 1000 / (len(audio) / rate), 'tail_tokens': tail_tokens,
                      'text': ''.join(emitted).replace('▁', ' ').strip()}


def run(bundle, audio_path, context_ms):
    audio, rate = sf.read(audio_path, dtype='float32')
    assert rate == 16000 and audio.ndim == 1
    result = decode(load(bundle), audio, context_ms)
    assert result['first_token_audio_ms'] < len(audio) / rate * 1000
    print(json.dumps(result, ensure_ascii=True))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('bundle', type=Path)
    parser.add_argument('audio', type=Path)
    parser.add_argument('context_ms', type=int, choices=[160, 320, 640])
    args = parser.parse_args()
    run(args.bundle, args.audio, args.context_ms)
