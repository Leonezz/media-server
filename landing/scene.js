// SVG carries the moving packets. Buttons and paths share a 700 × 560 coordinate system.
function createWiring(svg, sources, sinks) {
  function bank(buttons, incoming) {
    const x = incoming ? 105 : 574;
    return buttons.map((button, i) => {
      const offset = i - (buttons.length - 1) / 2;
      let y;
      const group = document.createElementNS(svg.namespaceURI, 'g');
      group.classList.add(incoming ? 'incoming' : 'outgoing');
      group.style.setProperty('--delay', -i * .52 + 's');
      group.innerHTML = '<path class="wire"/><path class="pulse"/>' +
        '<circle class="terminal-dot" r="4"/>';
      const [wire, pulse, dot] = group.children;
      dot.setAttribute('cx', x);
      svg.append(group);

      function layout(scale) {
        // Keep adjacent touch targets separate on narrow diagrams. SVG paths
        // and HTML buttons must move together when the diagram changes size.
        const spacing = Math.max(incoming ? 66 : 44, 25 * scale);
        y = 244 + offset * spacing;
        button.style.top = y / 560 * 100 + '%';
        dot.setAttribute('cy', y);
      }

      function position([endX, endY]) {
        const from = incoming ? x : endX, to = incoming ? endX : x;
        const startY = incoming ? y : endY, finishY = incoming ? endY : y;
        const bend = (to - from) * .52;
        const path = 'M' + from + ' ' + startY + ' C' + (from + bend) + ' ' + startY +
          ' ' + (to - bend) + ' ' + finishY + ' ' + to + ' ' + finishY;
        wire.setAttribute('d', path);
        pulse.setAttribute('d', path);
      }
      return { button, group, layout, position };
    });
  }

  const inputs = bank(sources, true);
  const outputs = bank(sinks, false);
  const sockets = [inputs, outputs].map(ports => {
    const socket = document.createElementNS(svg.namespaceURI, 'g');
    socket.innerHTML = '<circle r="13" fill="#00a9652b"/><circle r="7" class="socket"/><circle r="3.5" fill="#00985e"/>';
    svg.append(socket);
    return point => {
      socket.setAttribute('transform', 'translate(' + point.join(' ') + ')');
      ports.forEach(port => port.position(point));
    };
  });

  return {
    resize() {
      const scale = 700 / (svg.getBoundingClientRect().width || 700);
      for (const port of [...inputs, ...outputs]) port.layout(scale);
    },
    select(source, sink) {
      for (const { group, button } of [...inputs, ...outputs]) {
        group.classList.toggle('selected', button === source || button === sink);
      }
    },
    position(points = null) {
      sockets[0](points?.[0] || [188, 222]);
      sockets[1](points?.[1] || [512, 233]);
    },
  };
}

// The cutaway uses three independently projected glass plates. Repaint only on scroll or selection.
function createMediaScene(canvas) {
  const ctx = canvas.getContext('2d');
  const tau = 2 * Math.PI;

  function gradient(x, y, colors) {
    const fill = ctx.createLinearGradient(-x, -y, x, y);
    colors.forEach((color, i) => fill.addColorStop(i / (colors.length - 1), color));
    return fill;
  }

  function line(points, color, width = 1) {
    ctx.beginPath();
    for (const [x, y] of points) ctx.lineTo(x, y);
    ctx.lineWidth = width;
    ctx.strokeStyle = color;
    ctx.stroke();
  }

  function dot(x, y, radius, color) {
    ctx.beginPath();
    ctx.arc(x, y, radius, 0, tau);
    ctx.fillStyle = color;
    ctx.fill();
  }

  function rect(size, radius) {
    const path = new Path2D();
    path.roundRect(-size, -size, size * 2, size * 2, radius);
    return path;
  }

  function paint(path, fill, stroke, width = 1) {
    if (fill) {
      ctx.fillStyle = fill;
      ctx.fill(path);
    }
    if (stroke) {
      ctx.strokeStyle = stroke;
      ctx.lineWidth = width;
      ctx.stroke(path);
    }
  }

  function lettering(text, y, size, color, x = 0) {
    ctx.fillStyle = color;
    ctx.font = 'bold ' + size + 'px Menlo, monospace';
    ctx.textAlign = 'center';
    ctx.fillText(text, x, y);
  }

  // Gold contacts, concentric mounting holes and angled traces are etched in the plate plane.
  function board(layer, angle, video, audio) {
    paint(rect(134, 20), null, '#ffffffde', 2);
    paint(rect(130, 17), null, '#00864d4a');
    for (let side = 0; side < 4; side++) {
      dot(114, 114, 7, '#01845a73');
      dot(114, 114, 5.5, '#f6fff9');
      dot(114, 114, 3.2, '#008961');
      for (let i = -9; i <= 9; i++) {
        const x = i * 6;
        const via = x * 1.62;
        const end = 99 + (i * i + side * 2) % 5 * 5;
        const points = [[x, 59], [x, 73], [via, 73 + Math.abs(x - via)], [via, end]];
        line(points, '#ffffffb5', 2.6);
        line(points, i % 4 === 0 ? '#008e59bf' : '#0d98614d', 1);
        dot(via, end, 2.2, i % 4 === 0 ? '#008953' : '#55b790');
        dot(via, end, 1, '#fbfff3');
        if (layer === 1) line([[x, 60], [x, 71]], '#dfb366', 3);
      }
      for (let i = 0; i < 7; i++) {
        dot(99, 46 + i * 8, 1.8, '#01865f9c');
        dot(106, 46 + i * 8, 1.8, '#ffffffec');
      }
      ctx.rotate(tau / 4);
    }
    if (layer === 1) {
      paint(rect(65, 10), gradient(30, 75, ['#006a49', '#59eca7', '#004e38']), '#f6ffef', 2);
      paint(rect(59, 6), gradient(-60, 40, ['#00583e', '#063e31', '#00794a']), '#0ba467', 1.5);
      paint(rect(54, 4), null, '#8cf0ba6b');
      ctx.rotate(-angle - .42);
      lettering('StreamCenter', -6, 13.4, '#f4fff6');
      line([[-35, 2], [35, 2]], '#79f9b393');
      lettering(video + ' + ' + audio, 20, 11.8, '#95ffc4');
      return;
    }

    ctx.rotate(-angle);
    for (const r of [68, 60, 53]) {
      dot(0, 0, r, r === 53 ? gradient(0, 58, ['#13c881', '#008957', '#006e49']) : '#edfff6b8');
      ctx.strokeStyle = r === 60 ? '#12af6b' : '#ffffff';
      ctx.lineWidth = 2;
      ctx.stroke();
    }
    if (layer === 0) {
      const play = new Path2D('M-17 -25 Q-17 -34 -10 -30 L32 -5 Q39 0 32 5 L-10 30 Q-17 34 -17 25Z');
      paint(play, gradient(0, 33, ['#ffffff', '#bfffe1']), 'white', 2);
    } else {
      for (let i = 0; i < 5; i++) {
        line([[0, 0], [35, 0]], '#e3fff2', 3);
        dot(35, 0, 6.5, '#f3fff7');
        ctx.rotate(tau / 5);
      }
      dot(0, 0, 11, 'white');
    }
  }

  function plate(layer, y, size, angle, pitch, energy, opacity, video, audio) {
    ctx.save();
    ctx.globalAlpha = opacity;
    ctx.translate(350, y);
    ctx.scale(size, size);
    const c = Math.cos(angle), s = Math.sin(angle);
    const axes = new DOMMatrix([c, s * pitch, -s, c * pitch, 0, 0]);
    const face = new Path2D();
    face.addPath(rect(145, 28), axes);

    // Project the cut edges vertically so that reflections stay fixed as the plate rotates.
    const edge = gradient(188, 0, ['#b0ffda', '#00815a', '#dbfff1', '#45e696', '#018854',
      '#00b970', '#afffe0', '#008956', '#038958', '#e0fff6', '#009a60', '#aeffde', '#008561']);
    const glass = gradient(183, 0, ['#e8fffc', '#56cfa6', '#edfff9', '#adf9db', '#67e2ad',
      '#d8ffef', '#faffff', '#69d8a3', '#beffdf', '#d7fff3', '#45bc91', '#edfff9']);
    ctx.save();
    ctx.translate(0, 30);
    ctx.shadowColor = '#0068425c';
    ctx.shadowBlur = 19 * size;
    paint(face, '#009c5a4d');
    ctx.restore();
    for (let offset = 22; offset >= 2; offset -= 2) {
      ctx.save();
      ctx.translate(0, offset);
      paint(face, glass, offset === 14 || offset === 22 || offset === 4 ? edge : null, offset === 14 ? 4 : 1.5);
      ctx.restore();
    }
    paint(face, gradient(-75, 130, ['#ddfff1', '#fbfffe', '#d0f6e8', '#a3efd0']), '#16a272', 2);
    ctx.save();
    ctx.globalAlpha *= energy;
    paint(face, gradient(-130, 100, ['#e3fff2', '#a7fcd0', '#58e8a4', '#c8ffea', '#4de5a0']));
    ctx.restore();

    ctx.transform(c, s * pitch, -s, c * pitch, 0, 0);
    paint(rect(142, 26), null, '#ffffff', 3.6);
    paint(rect(139, 24), null, '#33af78aa', 1.2);
    ctx.save();
    board(layer, angle, video, audio);
    ctx.restore();
    paint(rect(141, 25), gradient(120, 43, ['#ffffff6e', '#ffffff00', '#ffffff2a', '#ffffff00', '#ffffff00']));
    ctx.restore();
  }

  function timeline(replay, opacity) {
    ctx.save();
    ctx.globalAlpha = opacity;
    ctx.translate(350, 0);
    const green = '#008653';
    lettering('KEY → GOP', 442, 16, replay ? green : '#708d80', -85);
    lettering('LIVE', 442, 16, green, 170);
    for (let i = 0; i < 20; i++) {
      const x = -205 + i * 21;
      const key = i === 4 || i === 16;
      const on = i >= 16 || (replay && i >= 4);
      ctx.fillStyle = on ? key ? '#007849' : '#24c685' : '#cae3d6';
      ctx.beginPath();
      ctx.roundRect(x, key ? 376 : 385, 14, key ? 42 : 24, 3);
      ctx.fill();
    }
    line([[127, 369], [127, 445]], green, 1.5);
    ctx.restore();
  }

  function draw(progress, replay, video, audio) {
    const step = Math.min(2, Math.floor(progress));
    const f = progress - step;
    const t = f * f * (3 - 2 * f);
    const blend = (...v) => v[step] + (v[step + 1] - v[step]) * t;
    const angle = blend(45, 33, 66, 122) * Math.PI / 180;
    const pitch = blend(.51, .48, .62, .49);
    const levels = [
      [blend(145, 122, 78, 83), blend(.9, .99, .5, .66), blend(.7, 1, 0, 0), blend(1, 1, .22, .65)],
      [blend(225, 250, 209, 172), blend(.9, .91, 1.12, .76), blend(.5, 0, 1, 0), 1],
      [blend(306, 337, 269, 318), blend(.9, .88, .75, 1.02), blend(0, 0, 0, 1), blend(1, .92, .32, 1)],
    ];
    const resolution = Math.max(1, Math.min(2, Math.ceil(canvas.clientWidth * devicePixelRatio / 700 * 2) / 2));
    if (canvas.width !== 700 * resolution) {
      canvas.width = 700 * resolution;
      canvas.height = 560 * resolution;
    }
    ctx.setTransform(resolution, 0, 0, resolution, 0, 0);
    ctx.clearRect(0, 0, 700, 560);
    ctx.lineCap = 'round';
    for (let i = 0; i < 4; i++) {
      const a = angle + Math.PI / 4 + i * tau / 4;
      ctx.setLineDash([3, 6]);
      line(levels.map(([y, s]) => [350 + 175 * s * Math.cos(a), y + 175 * s * pitch * Math.sin(a)]), '#218e668c');
      ctx.setLineDash([]);
    }
    for (let i = 2; i >= 0; i--) {
      const [y, scale, power, alpha] = levels[i];
      plate(i, y, scale, angle, pitch, power, alpha, video, audio);
    }
    const cache = Math.min(1, Math.max(0, (blend(0, 0, 1, 0) - .36) * 3));
    if (cache > 0) timeline(replay, cache);
    // Stay inside the edge of the rotating square along the horizontal axis.
    const extent = 129 / Math.max(Math.abs(Math.cos(angle)), Math.abs(Math.sin(angle)));
    return [
      [350 - extent * blend(.9, .99, 1.12, .76), blend(182, 122, 206, 172)],
      [350 + extent * blend(.9, .88, 1.12, 1.02), blend(276, 337, 221, 318)],
    ];
  }

  return draw;
}
