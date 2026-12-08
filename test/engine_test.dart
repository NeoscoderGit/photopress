import 'package:flutter_test/flutter_test.dart';
import 'package:photopress/photopress.dart';

void main() {
  test('a failed native load is ioError at step load, then retried', () async {
    for (int i = 0; i < 2; i++) {
      await expectLater(
        PhotoPressEngine.create(),
        throwsA(
          isA<EngineFailure>()
              .having(
                (EngineFailure e) => e.code,
                'code',
                PhotoPressErrorCode.ioError,
              )
              .having((EngineFailure e) => e.number, 'number', 0)
              .having((EngineFailure e) => e.step, 'step', 'load')
              .having(
                (EngineFailure e) => e.message,
                'message',
                isNot(contains('/')),
              ),
        ),
      );
    }
  });
}
