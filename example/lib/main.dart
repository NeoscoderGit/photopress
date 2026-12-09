import 'dart:io';

import 'package:file_selector/file_selector.dart';
import 'package:image_picker/image_picker.dart';
import 'package:material_ui/material_ui.dart';
import 'package:photopress/photopress.dart';

import 'config.dart';
import 'cpu_affinity.dart';
import 'file_compress.dart';
import 'runner.dart';
import 'stats.dart';

void main() {
  WidgetsFlutterBinding.ensureInitialized();
  runApp(const ExampleApp());
}

class ExampleApp extends StatelessWidget {
  const ExampleApp({super.key});

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'PhotoPress example',
      theme: ThemeData(colorSchemeSeed: Colors.teal),
      home: const HomePage(),
    );
  }
}

const int _budgetBytes = 80000;

class HomePage extends StatefulWidget {
  const HomePage({super.key});

  @override
  State<HomePage> createState() => _HomePageState();
}

class _HomePageState extends State<HomePage> {
  final ImagePicker _picker = ImagePicker();
  PhotoPressEngine? _engine;
  bool _busy = false;
  String _status = 'Starting engine';
  int? _sourceBytes;
  int? _roundTripMs;
  InputFormat? _detected;
  bool _detectedKnown = false;
  CompressedPhoto? _photo;
  PhotoPressException? _error;
  Stats? _stats;
  PhotoFormat _format = Config.photoFormat;

  @override
  void initState() {
    super.initState();
    _start();
  }

  @override
  void dispose() {
    _engine?.dispose();
    super.dispose();
  }

  Future<PhotoPressEngine> _createEngine() {
    switch (Config.tier) {
      case 'low':
        return _forTier(DeviceTier.low);
      case 'mid':
        return _forTier(DeviceTier.mid);
      case 'high':
        return _forTier(DeviceTier.high);
      default:
        return PhotoPressEngine.create();
    }
  }

  // Measurement runs force a tier on purpose; apps use create().
  Future<PhotoPressEngine> _forTier(DeviceTier tier) =>
      // ignore: invalid_use_of_visible_for_testing_member
      PhotoPressEngine.createForTier(tier);

  Future<void> _start() async {
    try {
      final PhotoPressEngine engine = await _createEngine();
      if (Config.cpuMask.isNotEmpty) {
        final int n;
        try {
          n = CpuAffinity.pinAll(Config.cpuMask);
        } on Object catch (e) {
          engine.dispose();
          _failStart(
            e is ArgumentError || e is FormatException
                ? 'Bad CPU mask: ${Config.cpuMask}'
                : 'Pinning failed: ${e.runtimeType}',
          );
          return;
        }
        RunLog.emit('PHOTOPRESS_PIN mask=${Config.cpuMask} threads=$n');
        if (n == 0) {
          engine.dispose();
          _failStart('Pinned 0 threads; refusing to run the batch');
          return;
        }
      }
      if (!mounted) {
        engine.dispose();
        return;
      }
      setState(() {
        _engine = engine;
        _status = 'Ready, tier ${engine.tier.name}';
      });
      if (Config.autorun > 0) {
        await _runBatch(Config.autorun);
      }
    } on PhotoPressException catch (e) {
      if (mounted) {
        setState(() {
          _error = e;
          _status = 'Engine failed';
        });
      }
    }
  }

  void _failStart(String message) {
    if (mounted) {
      setState(() => _status = message);
    }
  }

  Future<void> _pick(ImageSource source) async {
    final XFile? file = await _picker.pickImage(source: source);
    if (file == null) {
      return;
    }
    await _compressOne(File(file.path));
  }

  /// Any file, not only images: the format is sniffed and the engine's verdict shown.
  Future<void> _pickFile() async {
    final XFile? file = await openFile();
    if (file == null) {
      return;
    }
    await _compressOne(File(file.path));
  }

  Future<void> _compressOne(File file) async {
    final PhotoPressEngine? engine = _engine;
    if (engine == null || _busy) {
      return;
    }
    setState(() {
      _busy = true;
      _error = null;
      _photo = null;
      _stats = null;
      _detected = null;
      _detectedKnown = false;
      _sourceBytes = null;
      _status = 'Compressing';
    });
    try {
      final FileOutcome out = await compressFile(
        engine,
        file,
        _format,
        onPhoto: _showPreview,
      );
      if (!mounted) {
        return;
      }
      if (out.ioError != null) {
        setState(() => _status = 'Cannot read file: ${out.ioError}');
        return;
      }
      setState(() {
        _detected = out.detected;
        _detectedKnown = true;
        _sourceBytes = out.sourceBytes;
        _roundTripMs = out.roundTripMs;
        _error = out.error;
        if (out.error != null) {
          _photo = null;
        }
        _status = out.error == null ? 'Done' : 'Failed';
      });
    } on FileSystemException catch (e) {
      if (mounted) {
        setState(() => _status = 'Cannot read file: ${e.message}');
      }
    } on Exception catch (e) {
      if (mounted) {
        setState(() => _status = 'Error: ${e.runtimeType}');
      }
    } finally {
      if (mounted) {
        setState(() => _busy = false);
      }
    }
  }

  /// Preview decoded and on screen: the end of the round trip.
  Future<void> _showPreview(CompressedPhoto photo) async {
    await precacheImage(MemoryImage(photo.preview), context);
    if (!mounted) {
      return;
    }
    setState(() => _photo = photo);
    await WidgetsBinding.instance.endOfFrame;
  }

  Future<void> _runBatch(int n) async {
    final PhotoPressEngine? engine = _engine;
    if (engine == null || _busy) {
      return;
    }
    final List<File> files;
    try {
      files = await batchPhotos();
    } on FileSystemException catch (e) {
      if (!mounted) {
        return;
      }
      setState(
        () =>
            _status = 'Cannot read photos/: ${e.osError?.message ?? e.message}',
      );
      return;
    }
    if (!mounted) {
      return;
    }
    if (files.isEmpty) {
      setState(() => _status = 'No JPEGs in the external files dir photos/');
      return;
    }
    setState(() {
      _busy = true;
      _error = null;
      _stats = null;
    });
    final List<int> samples = <int>[];
    try {
      for (int i = 0; i < n; i++) {
        final File file = files[i % files.length];
        if (!mounted) {
          return;
        }
        setState(() => _status = 'Batch ${i + 1} of $n');
        final Stopwatch sw = Stopwatch()..start();
        final CompressedPhoto photo = await engine.compressPhoto(
          file.path,
          format: _format,
        );
        await _showPreview(photo);
        sw.stop();
        final RunResult result = RunResult(
          index: i + 1,
          file: fileName(file),
          roundTripMs: sw.elapsedMilliseconds,
          photo: photo,
        );
        samples.add(result.roundTripMs);
        RunLog.emit(RunLog.run(result));
        if (i == 0 && Config.cpuMask.isNotEmpty) {
          // Bridge worker threads exist now: pin them too.
          CpuAffinity.pinAll(Config.cpuMask);
        }
        final int sourceBytes = await file.length();
        if (!mounted) {
          return;
        }
        setState(() {
          _sourceBytes = sourceBytes;
          _roundTripMs = result.roundTripMs;
        });
      }
      final Stats stats = Stats.of(samples);
      RunLog.emit(RunLog.summary(stats, engine.tier, _format));
      if (!mounted) {
        return;
      }
      setState(() {
        _stats = stats;
        _status = 'Batch done';
      });
    } on PhotoPressException catch (e) {
      if (!mounted) {
        return;
      }
      setState(() {
        _error = e;
        _status = 'Batch failed';
      });
    } finally {
      if (mounted) {
        setState(() => _busy = false);
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    final CompressedPhoto? photo = _photo;
    final PhotoPressException? error = _error;
    final Stats? stats = _stats;
    final bool ready = _engine != null && !_busy;
    return Scaffold(
      appBar: AppBar(title: const Text('PhotoPress example')),
      body: ListView(
        padding: const EdgeInsets.all(16),
        children: <Widget>[
          Text(_status, key: const Key('status')),
          const SizedBox(height: 8),
          Wrap(
            spacing: 8,
            children: <Widget>[
              FilledButton(
                key: const Key('pickFile'),
                onPressed: ready ? _pickFile : null,
                child: const Text('Pick file'),
              ),
              FilledButton(
                onPressed: ready ? () => _pick(ImageSource.gallery) : null,
                child: const Text('Gallery'),
              ),
              FilledButton(
                onPressed: ready ? () => _pick(ImageSource.camera) : null,
                child: const Text('Camera'),
              ),
              OutlinedButton(
                onPressed: ready ? () => _runBatch(Config.defaultBatch) : null,
                child: Text('Batch ${Config.defaultBatch}'),
              ),
            ],
          ),
          const SizedBox(height: 8),
          SegmentedButton<PhotoFormat>(
            key: const Key('format'),
            segments: const <ButtonSegment<PhotoFormat>>[
              ButtonSegment<PhotoFormat>(
                value: PhotoFormat.avif,
                label: Text('AVIF'),
              ),
              ButtonSegment<PhotoFormat>(
                value: PhotoFormat.webp,
                label: Text('WebP'),
              ),
            ],
            selected: <PhotoFormat>{_format},
            onSelectionChanged: _busy
                ? null
                : (Set<PhotoFormat> s) => setState(() => _format = s.first),
          ),
          if (_detectedKnown)
            Text(
              'Detected: ${_detected?.name ?? 'not an image'}'
              '${_roundTripMs == null ? '' : '   round trip $_roundTripMs ms'}',
              key: const Key('detected'),
            ),
          if (stats != null) _StatsView(stats: stats),
          if (error != null) _ErrorView(error: error),
          if (photo != null) ...<Widget>[
            const SizedBox(height: 12),
            Image.memory(photo.preview, height: 240, fit: BoxFit.contain),
            _PhotoFacts(
              photo: photo,
              tier: _engine?.tier,
              sourceBytes: _sourceBytes,
              roundTripMs: _roundTripMs,
            ),
          ],
        ],
      ),
    );
  }
}

class _StatsView extends StatelessWidget {
  const _StatsView({required this.stats});

  final Stats stats;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.only(top: 12),
      child: Text(
        'Round trip over ${stats.count} runs (ms)\n'
        'p50 ${stats.p50}   p90 ${stats.p90}   max ${stats.max}   '
        'mean ${stats.mean.round()}',
        key: const Key('stats'),
        style: Theme.of(context).textTheme.titleMedium,
      ),
    );
  }
}

class _ErrorView extends StatelessWidget {
  const _ErrorView({required this.error});

  final PhotoPressException error;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.only(top: 12),
      child: Text(
        'Error: ${error.code.name} (step: ${error.step})',
        key: const Key('error'),
        style: TextStyle(color: Theme.of(context).colorScheme.error),
      ),
    );
  }
}

class _PhotoFacts extends StatelessWidget {
  const _PhotoFacts({
    required this.photo,
    required this.tier,
    required this.sourceBytes,
    required this.roundTripMs,
  });

  final CompressedPhoto photo;
  final DeviceTier? tier;
  final int? sourceBytes;
  final int? roundTripMs;

  @override
  Widget build(BuildContext context) {
    final int total = photo.totalBytes;
    final List<String> lines = <String>[
      'Source: ${sourceBytes ?? '?'} B',
      'Image (${photo.format.name}): ${photo.image.length} B',
      'Thumbnail: ${photo.thumbnail?.length ?? 0} B',
      'Total: $total B of $_budgetBytes B${total <= _budgetBytes ? '' : '  OVER'}',
      'Preview: ${photo.preview.length} B',
      'Size: ${photo.width}x${photo.height}',
      'Tier: ${tier?.name ?? '?'}   speed ${photo.speedUsed}',
      'Engine: ${photo.elapsed.inMilliseconds} ms   round trip ${roundTripMs ?? '?'} ms',
      if (photo.overSizeCap) 'Warning: over the size cap',
    ];
    return Text(lines.join('\n'), key: const Key('facts'));
  }
}
