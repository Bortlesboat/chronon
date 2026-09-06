use chronon_process::{FrameRef, NativeFrameKind};
use std::io::{Seek, Write};

use super::{Error, FrameKind, ProfileFramePosition, ProfileWriter, Result};

#[derive(Clone, Copy)]
pub enum FrameEncoding {
    Source,
    Module { include_positions: bool },
}

impl FrameEncoding {
    pub fn position(self, frame: &FrameRef<'_>) -> Result<ProfileFramePosition> {
        match (self, frame) {
            (Self::Source, FrameRef::Python(frame)) => Ok(ProfileFramePosition {
                opcode: frame.opcode,
                ..ProfileFramePosition::line_only(frame.location.lineno)
            }),
            (Self::Module { include_positions }, FrameRef::Python(frame)) => {
                let mut position = ProfileFramePosition::line_only(frame.location.lineno.max(-1));
                if include_positions {
                    position.end_lineno = frame.location.end_lineno.max(-1);
                    position.column = frame.location.column.max(-1);
                    position.end_column = frame.location.end_column.max(-1);
                    position.opcode = frame.opcode;
                }
                Ok(position)
            }
            (_, FrameRef::Native(frame)) => {
                let Some(symbol) = frame.symbol() else {
                    return Ok(ProfileFramePosition::line_only(-1));
                };
                let line = symbol.line().map(i32::try_from).transpose();
                match self {
                    Self::Source => Ok(ProfileFramePosition {
                        column: symbol
                            .column()
                            .map(i32::try_from)
                            .transpose()
                            .map_err(|_| Error::IntegerOverflow("frame column"))?
                            .unwrap_or(-1),
                        ..ProfileFramePosition::line_only(
                            line.map_err(|_| Error::IntegerOverflow("frame line"))?
                                .unwrap_or(-1),
                        )
                    }),
                    Self::Module { .. } => Ok(ProfileFramePosition::line_only(
                        line.ok().flatten().unwrap_or(-1),
                    )),
                }
            }
        }
    }
}

impl<W: Write + Seek> ProfileWriter<W> {
    pub fn intern_frame_ref(
        &mut self,
        frame: &FrameRef<'_>,
        encoding: FrameEncoding,
    ) -> Result<(ProfileFramePosition, u32)> {
        let position = encoding.position(frame)?;
        let (file, kind) = match frame {
            FrameRef::Python(python) => (python.file_name.as_ref(), FrameKind::Python),
            FrameRef::Native(native) => match encoding {
                FrameEncoding::Source => (
                    native.symbol().map_or_else(
                        || frame.module_or_unknown(),
                        |symbol| symbol.file_or_module(),
                    ),
                    match native.kind {
                        NativeFrameKind::Native => FrameKind::Native,
                        NativeFrameKind::Kernel => FrameKind::Kernel,
                    },
                ),
                FrameEncoding::Module { .. } => (frame.module_or_unknown(), FrameKind::Native),
            },
        };
        let index =
            self.intern_frame_with_position_and_kind(file, &frame.display_name(), position, kind)?;
        Ok((position, index))
    }
}
