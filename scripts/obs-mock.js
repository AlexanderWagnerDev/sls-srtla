// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//
// Minimal obs-websocket v5 mock for the NOALBS live check: answers the
// handshake, Identify/Reidentify and the few OBS requests NOALBS needs before
// its switcher polls the stream servers.
const { WebSocketServer } = require("ws");

const port = Number(process.argv[2] || 4455);
const wss = new WebSocketServer({ port });
console.log(`obs-mock listening on ${port}`);

wss.on("connection", (ws) => {
  ws.send(JSON.stringify({
    op: 0,
    d: { obsWebSocketVersion: "5.5.0", rpcVersion: 1 },
  }));

  ws.on("message", (raw) => {
    let msg;
    try { msg = JSON.parse(raw.toString()); } catch { return; }

    // Identify (op 1) and Reidentify (op 3) are both answered with Identified
    // (op 2): obws waits for it before it continues.
    if (msg.op === 1 || msg.op === 3) {
      ws.send(JSON.stringify({ op: 2, d: { negotiatedRpcVersion: 1 } }));
      return;
    }

    if (msg.op === 6) {
      const { requestType, requestId } = msg.d;
      let responseData = {};
      if (requestType === "GetVersion") {
        responseData = {
          obsStudioVersion: "31.0.0",
          obsWebSocketVersion: "5.5.0",
          rpcVersion: 1,
          availableRequests: [],
          supportedImageFormats: ["png"],
          platform: "windows",
          platformDescription: "Windows 10 (10.0)",
        };
      } else if (requestType === "GetSceneList") {
        responseData = {
          currentProgramSceneName: "LIVE",
          currentPreviewSceneName: null,
          scenes: [
            { sceneName: "BRB", sceneIndex: 0 },
            { sceneName: "LOW", sceneIndex: 1 },
            { sceneName: "LIVE", sceneIndex: 2 },
          ],
        };
      } else if (requestType === "GetStudioModeEnabled") {
        responseData = { studioModeEnabled: false };
      } else if (requestType === "GetStreamStatus") {
        responseData = {
          outputActive: true,
          outputReconnecting: false,
          outputTimecode: "00:01:00.000",
          outputDuration: 60000,
          outputCongestion: 0,
          outputBytes: 1000000,
          outputSkippedFrames: 0,
          outputTotalFrames: 1800,
        };
      }
      ws.send(JSON.stringify({
        op: 7,
        d: { requestType, requestId, requestStatus: { result: true, code: 100 }, responseData },
      }));
    }
  });
});
