"""Feed one desktop Spiel voice into the demo's playback and WAV sinks."""

import json
from itertools import chain
import struct
import sys

def main():
    first_phrase = sys.stdin.readline()
    if not first_phrase:
        return

    import gi

    gi.require_version("Spiel", "1.0")
    gi.require_version("Gst", "1.0")
    from gi.repository import GLib, Gst, Spiel

    Gst.init(None)
    speaker = Spiel.Speaker.new_sync(None)
    loop = GLib.MainLoop()
    errors = []
    output = sys.stdout.buffer

    # A fixed format lets consecutive phrases share one WAV header even if
    # the desktop selects voices with different native sample rates.
    sink = Gst.parse_bin_from_description(
        "audioconvert ! audioresample ! audio/x-raw,format=S16LE,"
        "rate=48000,channels=1 ! appsink name=pcm sync=false emit-signals=true",
        True,
    )

    def sample(appsink):
        buffer = appsink.emit("pull-sample").get_buffer()
        data = buffer.extract_dup(0, buffer.get_size())
        if data:
            output.write(struct.pack("<I", len(data)))
            output.write(data)
            output.flush()
        return Gst.FlowReturn.OK

    def failed(_speaker, _utterance, error):
        errors.append(error.message)
        loop.quit()

    sink.get_by_name("pcm").connect("new-sample", sample)
    speaker.props.sink = sink
    speaker.connect("utterance-error", failed)
    speaker.connect("utterance-finished", lambda *_: loop.quit())

    for line in chain([first_phrase], sys.stdin):
        if not speaker.get_voices().get_n_items():
            raise RuntimeError("No desktop speech voices are available to Spiel.")
        speaker.speak(Spiel.Utterance(text=json.loads(line)))
        if errors:
            raise RuntimeError(errors[0])
        if speaker.props.speaking:
            loop.run()
        if errors:
            raise RuntimeError(errors[0])
        output.write(struct.pack("<I", 0))
        output.flush()


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        message = (str(error) or type(error).__name__).encode("utf-8")[:4096]
        sys.stdout.buffer.write(struct.pack("<i", -len(message)) + message)
        sys.stdout.buffer.flush()
        sys.exit(1)
