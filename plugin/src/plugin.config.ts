export default {
  ce_prefix: "clossless",
  identifier: "dev.ciderlossless.plugin",
  name: "Cider Lossless",
  description:
    "Routes non-Atmos playback to the local Rust FairPlay/ALAC lossless engine and displays live bitrate, sample rate, and bit depth in Cider's UI.",
  version: "0.4.0-preview",
  author: "CiderLossless",
  repo: "https://github.com/mrquantumoff/CiderLossless",
  pluginKitVersion: "4",
  entry: {
    "plugin.js": {
      type: "main",
    },
  },
};
