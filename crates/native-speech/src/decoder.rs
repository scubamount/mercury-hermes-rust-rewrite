//! Incremental decoder for Candle-format Whisper weights. Keys and values are
//! reused across emitted tokens; both caches reset at each audio window.
use candle_core::{Device, IndexOp, Result, Tensor};
use candle_nn::{LayerNorm, Module, ops::softmax_last_dim};
use candle_transformers::{
    models::whisper::Config,
    quantized_nn::{Embedding, Linear, layer_norm, linear, linear_no_bias},
    quantized_var_builder::VarBuilder,
};

struct Attention {
    query: Linear,
    key: Linear,
    value: Linear,
    out: Linear,
    heads: usize,
    cache: Option<(Tensor, Tensor)>,
}

impl Attention {
    fn load(n: usize, heads: usize, vb: VarBuilder) -> Result<Self> {
        Ok(Self {
            query: linear(n, n, vb.pp("q_proj"))?,
            key: linear_no_bias(n, n, vb.pp("k_proj"))?,
            value: linear(n, n, vb.pp("v_proj"))?,
            out: linear(n, n, vb.pp("out_proj"))?,
            heads,
            cache: None,
        })
    }

    fn heads(&self, x: Tensor) -> Result<Tensor> {
        let (batch, len, width) = x.dims3()?;
        x.reshape((batch, len, self.heads, width / self.heads))?
            .transpose(1, 2)
    }

    fn forward(
        &mut self,
        x: &Tensor,
        context: Option<&Tensor>,
        mask: Option<&Tensor>,
    ) -> Result<Tensor> {
        let width = x.dim(2)?;
        let scale = ((width / self.heads) as f64).powf(-0.25);
        let q = (self.heads(self.query.forward(x)?)? * scale)?;
        if context.is_none() || self.cache.is_none() {
            let from = context.unwrap_or(x);
            let k = (self.heads(self.key.forward(from)?)? * scale)?;
            let v = self.heads(self.value.forward(from)?)?.contiguous()?;
            self.cache = Some(if let Some((prev_k, prev_v)) = self.cache.as_ref() {
                // Only self-attention grows. Cross-attention projects the audio once.
                (
                    Tensor::cat(&[prev_k, &k], 2)?,
                    Tensor::cat(&[prev_v, &v], 2)?,
                )
            } else {
                (k, v)
            });
        }
        let (k, v) = self.cache.as_ref().expect("attention cache initialized");
        let scores = q.matmul(&k.transpose(2, 3)?)?;
        let scores = if let Some(mask) = mask {
            scores.broadcast_add(mask)?
        } else {
            scores
        };
        let values = softmax_last_dim(&scores)?
            .matmul(v)?
            .transpose(1, 2)?
            .flatten_from(2)?;
        self.out.forward(&values)
    }
}

struct Layer {
    causal: Attention,
    causal_norm: LayerNorm,
    cross: Attention,
    cross_norm: LayerNorm,
    mlp_in: Linear,
    mlp_out: Linear,
    mlp_norm: LayerNorm,
}

impl Layer {
    fn load(n: usize, heads: usize, vb: VarBuilder) -> Result<Self> {
        Ok(Self {
            causal: Attention::load(n, heads, vb.pp("self_attn"))?,
            causal_norm: layer_norm(n, 1e-5, vb.pp("self_attn_layer_norm"))?,
            cross: Attention::load(n, heads, vb.pp("encoder_attn"))?,
            cross_norm: layer_norm(n, 1e-5, vb.pp("encoder_attn_layer_norm"))?,
            mlp_in: linear(n, 4 * n, vb.pp("fc1"))?,
            mlp_out: linear(4 * n, n, vb.pp("fc2"))?,
            mlp_norm: layer_norm(n, 1e-5, vb.pp("final_layer_norm"))?,
        })
    }

    fn forward(&mut self, x: Tensor, audio: &Tensor, mask: Option<&Tensor>) -> Result<Tensor> {
        let causal = self
            .causal
            .forward(&self.causal_norm.forward(&x)?, None, mask)?;
        let x = (x + causal)?;
        let cross = self
            .cross
            .forward(&self.cross_norm.forward(&x)?, Some(audio), None)?;
        let x = (x + cross)?;
        let update = x
            .apply(&self.mlp_norm)?
            .apply(&self.mlp_in)?
            .gelu()?
            .apply(&self.mlp_out)?;
        x + update
    }
}

pub struct Decoder {
    tokens: Embedding,
    output: candle_core::quantized::QMatMul,
    positions: Tensor,
    layers: Vec<Layer>,
    norm: LayerNorm,
    mask: Tensor,
    offset: usize,
}

impl Decoder {
    pub fn load(vb: VarBuilder, config: &Config) -> Result<Self> {
        let n = config.d_model;
        let vocab = config.vocab_size;
        let positions = config.max_target_positions;
        let emb = vb.pp("embed_tokens");
        let masks = (0..positions)
            .flat_map(|i| (0..positions).map(move |j| if j > i { f32::NEG_INFINITY } else { 0.0 }))
            .collect::<Vec<_>>();
        Ok(Self {
            output: candle_core::quantized::QMatMul::from_arc(emb.get((vocab, n), "weight")?)?,
            tokens: Embedding::new(vocab, n, emb)?,
            positions: vb
                .get((positions, n), "embed_positions.weight")?
                .dequantize(vb.device())?,
            layers: (0..config.decoder_layers)
                .map(|i| {
                    Layer::load(
                        n,
                        config.decoder_attention_heads,
                        vb.pp(format!("layers.{i}")),
                    )
                })
                .collect::<Result<_>>()?,
            norm: layer_norm(n, 1e-5, vb.pp("layer_norm"))?,
            mask: Tensor::from_vec(masks, (positions, positions), vb.device())?,
            offset: 0,
        })
    }

    pub fn reset(&mut self) {
        self.offset = 0;
        for layer in &mut self.layers {
            layer.causal.cache = None;
            layer.cross.cache = None;
        }
    }

    pub fn forward(&mut self, tokens: &[u32], audio: &Tensor) -> Result<Tensor> {
        let start = self.offset;
        let end = start + tokens.len();
        let ids = Tensor::new(tokens, &Device::Cpu)?.unsqueeze(0)?;
        let positions = self.positions.narrow(0, start, tokens.len())?;
        let mut x = self.tokens.forward(&ids)?.broadcast_add(&positions)?;
        // A causal mask is needed when this batch includes a second token.
        let mask = tokens
            .get(1)
            .map(|_| self.mask.i((start..end, 0..end)))
            .transpose()?;
        for layer in &mut self.layers {
            x = layer.forward(x, audio, mask.as_ref())?;
        }
        self.offset = end;
        self.norm.forward(&x)
    }

    pub fn logits(&self, x: &Tensor) -> Result<Tensor> {
        self.output.forward(x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use candle_core::quantized::{GgmlDType, QTensor, gguf_file};
    use candle_transformers::models::whisper::quantized_model::Whisper;

    fn decoder_fixture() -> Result<(Config, VarBuilder)> {
        let config = Config {
            num_mel_bins: 4,
            max_source_positions: 8,
            d_model: 16,
            encoder_attention_heads: 4,
            encoder_layers: 0,
            vocab_size: 24,
            max_target_positions: 12,
            decoder_attention_heads: 4,
            decoder_layers: 2,
            suppress_tokens: Vec::new(),
        };
        let width = config.d_model;
        let mut tensors = Vec::new();
        let mut add = |name: &str, shape: &[usize]| -> Result<()> {
            let seed = 13 * tensors.len();
            let center = if name.ends_with("norm.weight") {
                1.0
            } else {
                0.0
            };
            let values = (0..shape.iter().product())
                .map(|index| {
                    let level = ((37 * index + index / 3 + seed) % 101) as f32;
                    center + (level - 50.0) / 220.0
                })
                .collect::<Vec<_>>();
            let tensor = Tensor::from_vec(values, shape, &Device::Cpu)?;
            tensors.push((name.to_owned(), QTensor::quantize(&tensor, GgmlDType::F32)?));
            Ok(())
        };
        // Whisper::load also loads an encoder. The test supplies its output directly.
        add(
            "model.encoder.conv1.weight",
            &[width, config.num_mel_bins, 3],
        )?;
        add("model.encoder.conv1.bias", &[width])?;
        add("model.encoder.conv2.weight", &[width, width, 3])?;
        add("model.encoder.conv2.bias", &[width])?;
        add("model.encoder.layer_norm.weight", &[width])?;
        add("model.encoder.layer_norm.bias", &[width])?;
        add(
            "model.decoder.embed_tokens.weight",
            &[config.vocab_size, width],
        )?;
        add(
            "model.decoder.embed_positions.weight",
            &[config.max_target_positions, width],
        )?;
        add("model.decoder.layer_norm.weight", &[width])?;
        add("model.decoder.layer_norm.bias", &[width])?;
        for index in 0..config.decoder_layers {
            let prefix = format!("model.decoder.layers.{index}");
            for attention in ["self_attn", "encoder_attn"] {
                for proj in ["q_proj", "k_proj", "v_proj", "out_proj"] {
                    add(
                        &format!("{prefix}.{attention}.{proj}.weight"),
                        &[width, width],
                    )?;
                    if proj != "k_proj" {
                        add(&format!("{prefix}.{attention}.{proj}.bias"), &[width])?;
                    }
                }
            }
            for norm in [
                "self_attn_layer_norm",
                "encoder_attn_layer_norm",
                "final_layer_norm",
            ] {
                add(&format!("{prefix}.{norm}.weight"), &[width])?;
                add(&format!("{prefix}.{norm}.bias"), &[width])?;
            }
            add(&format!("{prefix}.fc1.weight"), &[4 * width, width])?;
            add(&format!("{prefix}.fc1.bias"), &[4 * width])?;
            add(&format!("{prefix}.fc2.weight"), &[width, 4 * width])?;
            add(&format!("{prefix}.fc2.bias"), &[width])?;
        }
        let tensors = tensors
            .iter()
            .map(|(name, tensor)| (name.as_str(), tensor))
            .collect::<Vec<_>>();
        let mut buffer = std::io::Cursor::new(Vec::new());
        gguf_file::write(&mut buffer, &[], &tensors)?;
        Ok((
            config,
            VarBuilder::from_gguf_buffer(buffer.get_ref(), &Device::Cpu)?,
        ))
    }

    fn assert_close(actual: &Tensor, expected: &Tensor) -> Result<()> {
        assert_eq!(actual.shape(), expected.shape());
        let error = (actual - expected)?.abs()?.max_all()?.to_scalar::<f32>()?;
        assert!(error < 1e-4, "maximum absolute error {error}");
        Ok(())
    }

    #[test]
    fn cached_hidden_states_match_full_prefix_and_reset() -> anyhow::Result<()> {
        // F32 weights keep the cache comparison independent of the quantized CPU kernels
        // selected for batched and single-token inputs. The speech fixtures exercise Q8.
        let (config, vb) = decoder_fixture()?;
        let tokens = [2u32, 5, 11, 6, 4, 18, 3];
        let frames = config.max_source_positions;
        let audio = Tensor::arange(0_u32, (frames * config.d_model) as u32, &Device::Cpu)?
            .to_dtype(candle_core::DType::F32)?
            .reshape((1, frames, config.d_model))?;
        let audio = (audio / 11.0)?.sin()?;
        let mut incremental = Decoder::load(vb.pp("model.decoder"), &config)?;
        let mut original = Whisper::load(&vb, config)?.decoder;
        let mut start = 0;
        for end in [3, 5, 6, tokens.len()] {
            let actual = incremental.forward(&tokens[start..end], &audio)?;
            let ids = Tensor::new(&tokens[..end], &Device::Cpu)?.unsqueeze(0)?;
            let expected = original
                .forward(&ids, &audio, true)?
                .narrow(1, start, end - start)?;
            assert_close(&actual, &expected)?;
            assert_close(
                &incremental.logits(&actual)?,
                &original.final_linear(&expected)?,
            )?;
            for layer in &incremental.layers {
                let (keys, values) = layer.causal.cache.as_ref().unwrap();
                assert_eq!(keys.dim(2)?, end);
                assert_eq!(values.dim(2)?, end);
                let (keys, values) = layer.cross.cache.as_ref().unwrap();
                assert_eq!(keys.dim(2)?, frames);
                assert_eq!(values.dim(2)?, frames);
            }
            start = end;
        }
        incremental.reset();
        let first = incremental.forward(&tokens[..3], &audio)?;
        incremental.reset();
        let again = incremental.forward(&tokens[..3], &audio)?;
        assert_close(&first, &again)?;
        let different_audio = (&audio * -1.0)?;
        incremental.reset();
        let actual = incremental.forward(&tokens[..3], &different_audio)?;
        let ids = Tensor::new(&tokens[..3], &Device::Cpu)?.unsqueeze(0)?;
        let expected = original.forward(&ids, &different_audio, true)?;
        assert_close(&actual, &expected)?;
        Ok(())
    }
}
