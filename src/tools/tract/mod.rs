//! ONNX models run with `tract`: pure-Rust inference, so there's no runtime
//! library to link or ship per target. Only translates tract's types and
//! errors: what to run, and on which inputs, is up to the domain using a
//! model. Callers still run it through `tools::onnx::exclusively`, so every
//! on-device model takes turns.

use std::path::Path;
use std::sync::Arc;

use tract_linalg::multithread::{self, Executor};
use tract_onnx::prelude::*;

use crate::error::{ErrorContext, ErrorKind, Result};

/// An ONNX model, optimized for this device, with a thread pool of its own.
pub(crate) struct Model {
    plan: Arc<TypedRunnableModel>,
    inputs: Vec<String>,
    executor: Executor,
}

impl Model {
    /// Loads the ONNX model at `path`, keeping only its `output` output, to
    /// run on at most `threads` threads.
    pub(crate) fn load(path: &Path, output: &str, threads: usize) -> Result<Self> {
        let (plan, inputs) = optimized(path, output)
            .map_err(ErrorKind::Tract)
            .with_context(|| format!("failed to load the ONNX model {}", path.display()))?;

        Ok(Self {
            plan,
            inputs,
            executor: executor(threads)
                .with_context(|| format!("failed to start the threads of {}", path.display()))?,
        })
    }

    /// The model's input names, in the order [`Self::run`] takes them.
    pub(crate) fn inputs(&self) -> &[String] {
        &self.inputs
    }

    /// Runs the model on one `i64` tensor of `shape` per input, in
    /// [`Self::inputs`]' order, and returns its `f32` output's shape and
    /// values.
    pub(crate) fn run(
        &self,
        shape: &[usize],
        inputs: Vec<Vec<i64>>,
    ) -> Result<(Vec<usize>, Vec<f32>)> {
        let inputs = inputs
            .into_iter()
            .map(|values| tract_ndarray::ArrayD::from_shape_vec(shape, values))
            .map(|array| array.map(|array| Tensor::from(array).into()))
            .collect::<std::result::Result<TVec<TValue>, _>>()
            .map_err(|err| ErrorKind::InvalidModel(format!("mismatched model input: {err}")))
            .context("failed to build the model's inputs")?;

        let outputs =
            multithread::multithread_tract_scope(self.executor.clone(), || self.plan.run(inputs))
                .map_err(ErrorKind::Tract)
                .context("failed to run the model")?;
        let output = outputs
            .into_iter()
            .next()
            .ok_or_else(|| ErrorKind::InvalidModel("the model returned no output".to_string()))
            .context("failed to read the model's output")?;
        let values = output
            .try_as_plain_ram()
            .and_then(|plain| plain.as_slice::<f32>().map(<[f32]>::to_vec))
            .map_err(ErrorKind::Tract)
            .context("failed to read the model's output as floats")?;

        Ok((output.shape().to_vec(), values))
    }
}

/// The optimized plan of the model at `path`, with only its `output` output,
/// and its input names.
fn optimized(path: &Path, output: &str) -> TractResult<(Arc<TypedRunnableModel>, Vec<String>)> {
    let mut model = tract_onnx::onnx().model_for_path(path)?;
    let outlet = model
        .find_outlet_label(output)
        .ok_or_else(|| TractError::msg(format!("the model has no {output} output")))?;
    model.select_output_outlets(&[outlet])?;
    let inputs = model
        .input_outlets()?
        .iter()
        .map(|outlet| model.node(outlet.node).name.clone())
        .collect();

    Ok((model.into_optimized()?.into_runnable()?, inputs))
}

/// Runs a model on `threads` threads: the caller's alone when that's one,
/// else a pool of that many.
fn executor(threads: usize) -> Result<Executor> {
    if threads <= 1 {
        return Ok(Executor::SingleThread);
    }

    let pool = rayon::ThreadPoolBuilder::new()
        .thread_name(|i| format!("fyde-model-{i}"))
        .num_threads(threads)
        .build()
        .map_err(|err| ErrorKind::InvalidModel(format!("no thread pool: {err}")))
        .with_context(|| format!("failed to start a {threads}-thread pool"))?;
    Ok(Executor::MultiThread(Arc::new(pool)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    /// A minimal ONNX model, hand-encoded with `prost`: a single `Cast` node
    /// from an `int64` tensor `x` of any length to a `float` one, `y`, plus
    /// an unused `float` copy of it, `z`.
    mod cast_model {
        #[derive(Clone, PartialEq, prost::Message)]
        pub(super) struct ModelProto {
            #[prost(int64, tag = "1")]
            pub(super) ir_version: i64,
            #[prost(message, optional, tag = "7")]
            pub(super) graph: Option<GraphProto>,
            #[prost(message, repeated, tag = "8")]
            pub(super) opset_import: Vec<OperatorSetIdProto>,
        }

        #[derive(Clone, PartialEq, prost::Message)]
        pub(super) struct OperatorSetIdProto {
            #[prost(string, tag = "1")]
            pub(super) domain: String,
            #[prost(int64, tag = "2")]
            pub(super) version: i64,
        }

        #[derive(Clone, PartialEq, prost::Message)]
        pub(super) struct GraphProto {
            #[prost(message, repeated, tag = "1")]
            pub(super) node: Vec<NodeProto>,
            #[prost(string, tag = "2")]
            pub(super) name: String,
            #[prost(message, repeated, tag = "11")]
            pub(super) input: Vec<ValueInfoProto>,
            #[prost(message, repeated, tag = "12")]
            pub(super) output: Vec<ValueInfoProto>,
        }

        #[derive(Clone, PartialEq, prost::Message)]
        pub(super) struct NodeProto {
            #[prost(string, repeated, tag = "1")]
            pub(super) input: Vec<String>,
            #[prost(string, repeated, tag = "2")]
            pub(super) output: Vec<String>,
            #[prost(string, tag = "4")]
            pub(super) op_type: String,
            #[prost(message, repeated, tag = "5")]
            pub(super) attribute: Vec<AttributeProto>,
        }

        #[derive(Clone, PartialEq, prost::Message)]
        pub(super) struct AttributeProto {
            #[prost(string, tag = "1")]
            pub(super) name: String,
            #[prost(int64, tag = "3")]
            pub(super) i: i64,
            /// `AttributeProto.AttributeType`: 2 is `INT`.
            #[prost(int32, tag = "20")]
            pub(super) r#type: i32,
        }

        #[derive(Clone, PartialEq, prost::Message)]
        pub(super) struct ValueInfoProto {
            #[prost(string, tag = "1")]
            pub(super) name: String,
            #[prost(message, optional, tag = "2")]
            pub(super) r#type: Option<TypeProto>,
        }

        #[derive(Clone, PartialEq, prost::Message)]
        pub(super) struct TypeProto {
            #[prost(message, optional, tag = "1")]
            pub(super) tensor_type: Option<TensorTypeProto>,
        }

        #[derive(Clone, PartialEq, prost::Message)]
        pub(super) struct TensorTypeProto {
            /// `TensorProto.DataType`: 1 is `FLOAT`, 7 `INT64`.
            #[prost(int32, tag = "1")]
            pub(super) elem_type: i32,
            #[prost(message, optional, tag = "2")]
            pub(super) shape: Option<TensorShapeProto>,
        }

        #[derive(Clone, PartialEq, prost::Message)]
        pub(super) struct TensorShapeProto {
            #[prost(message, repeated, tag = "1")]
            pub(super) dim: Vec<Dimension>,
        }

        #[derive(Clone, PartialEq, prost::Message)]
        pub(super) struct Dimension {
            #[prost(string, tag = "2")]
            pub(super) dim_param: String,
        }

        pub(super) fn encode() -> Vec<u8> {
            let tensor = |name: &str, elem_type| ValueInfoProto {
                name: name.into(),
                r#type: Some(TypeProto {
                    tensor_type: Some(TensorTypeProto {
                        elem_type,
                        shape: Some(TensorShapeProto {
                            dim: vec![Dimension {
                                dim_param: "n".into(),
                            }],
                        }),
                    }),
                }),
            };
            let node = |op_type: &str, input: &str, output: &str, attribute| NodeProto {
                input: vec![input.into()],
                output: vec![output.into()],
                op_type: op_type.into(),
                attribute,
            };
            let to_float = AttributeProto {
                name: "to".into(),
                i: 1,
                r#type: 2,
            };
            let model = ModelProto {
                ir_version: 8,
                opset_import: vec![OperatorSetIdProto {
                    domain: String::new(),
                    version: 17,
                }],
                graph: Some(GraphProto {
                    name: "cast".into(),
                    node: vec![
                        node("Cast", "x", "y", vec![to_float]),
                        node("Identity", "y", "z", vec![]),
                    ],
                    input: vec![tensor("x", 7)],
                    output: vec![tensor("z", 1), tensor("y", 1)],
                }),
            };

            prost::Message::encode_to_vec(&model)
        }
    }

    fn write_file(dir: &tempfile::TempDir, name: &str, content: &[u8]) -> std::path::PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn load_keeps_the_requested_output_and_runs_on_any_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(&dir, "cast.onnx", &cast_model::encode());

        let model = Model::load(&path, "y", 2).unwrap();

        assert_eq!(model.inputs(), ["x"]);
        for values in [vec![1, 2, 3], vec![-4, 5]] {
            let (shape, output) = model.run(&[values.len()], vec![values.clone()]).unwrap();

            assert_eq!(shape, [values.len()]);
            assert_eq!(output, values.iter().map(|&v| v as f32).collect::<Vec<_>>());
        }
    }

    #[test]
    fn load_runs_on_a_single_thread() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(&dir, "cast.onnx", &cast_model::encode());

        let model = Model::load(&path, "y", 1).unwrap();

        assert!(matches!(model.executor, Executor::SingleThread));
        assert_eq!(
            model.run(&[1], vec![vec![7]]).unwrap(),
            (vec![1], vec![7.0])
        );
    }

    #[test]
    fn load_fails_with_context_on_an_unknown_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(&dir, "cast.onnx", &cast_model::encode());

        let err = Model::load(&path, "last_hidden_state", 1).err().unwrap();

        assert_eq!(err.code(), ErrorCode::ModelLoadFailed);
        assert!(err.has_context());
        assert!(err.to_string().contains("last_hidden_state"), "{err}");
    }

    #[test]
    fn load_fails_with_context_on_a_corrupt_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(&dir, "corrupt.onnx", b"definitely not a protobuf model");

        let err = Model::load(&path, "y", 1).err().unwrap();

        assert_eq!(err.code(), ErrorCode::ModelLoadFailed);
        assert!(err.has_context());
        assert!(err.to_string().contains("corrupt.onnx"), "{err}");
    }

    #[test]
    fn load_fails_with_context_on_a_missing_model() {
        let dir = tempfile::tempdir().unwrap();

        let err = Model::load(&dir.path().join("missing.onnx"), "y", 1)
            .err()
            .unwrap();

        assert_eq!(err.code(), ErrorCode::ModelLoadFailed);
        assert!(err.has_context());
    }

    #[test]
    fn run_rejects_values_that_dont_match_the_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(&dir, "cast.onnx", &cast_model::encode());
        let model = Model::load(&path, "y", 1).unwrap();

        let err = model.run(&[3], vec![vec![1, 2]]).unwrap_err();

        assert_eq!(err.code(), ErrorCode::ModelLoadFailed);
        assert!(err.has_context());
    }

    #[test]
    fn run_fails_with_context_on_a_missing_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(&dir, "cast.onnx", &cast_model::encode());
        let model = Model::load(&path, "y", 1).unwrap();

        let err = model.run(&[1], vec![]).unwrap_err();

        assert_eq!(err.code(), ErrorCode::ModelLoadFailed);
        assert!(err.has_context());
    }
}
