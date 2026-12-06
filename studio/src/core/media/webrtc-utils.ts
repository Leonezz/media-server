export function waitIceGatheringComplete(pc: RTCPeerConnection, timeoutMs = 2000): Promise<void> {
  if (pc.iceGatheringState === 'complete') return Promise.resolve();
  return new Promise((resolve) => {
    const timer = window.setTimeout(() => {
      pc.removeEventListener('icegatheringstatechange', onState);
      resolve();
    }, timeoutMs);
    function onState() {
      if (pc.iceGatheringState === 'complete') {
        window.clearTimeout(timer);
        pc.removeEventListener('icegatheringstatechange', onState);
        resolve();
      }
    }
    pc.addEventListener('icegatheringstatechange', onState);
  });
}

export function preferH264OnTransceiver(transceiver: RTCRtpTransceiver) {
  try {
    if (typeof RTCRtpSender.getCapabilities === 'function') {
      const caps = RTCRtpSender.getCapabilities('video');
      if (caps?.codecs && typeof transceiver.setCodecPreferences === 'function') {
        const h264 = caps.codecs.filter((c) => c.mimeType.toLowerCase() === 'video/h264');
        const rest = caps.codecs.filter((c) => c.mimeType.toLowerCase() !== 'video/h264');
        if (h264.length > 0) {
          transceiver.setCodecPreferences([...h264, ...rest]);
        }
      }
    }
  } catch {
    // ignore browser-specific codec preference errors
  }
}
