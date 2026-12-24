from datetime import date, datetime, timedelta
import math

import pyarrow as pa
import pyarrow.parquet as pq
import pytest

from quant_bench import QuantBench, QuantBenchError
from quant_bench.ml import prepare_predictions
from test_client import QuantBenchTests


def table(dates=None, symbols=None, scores=None):
    return pa.table({'date': dates if dates is not None else ['2024-01-02'] * 4,
                     'symbol': symbols if symbols is not None else ['US:A', 'US:B', 'US:C', 'US:D'],
                     'score': scores if scores is not None else [1., 2., 3., 4.]})


def prepare(t, ratio=0.5):
    return prepare_predictions(t, 'date', 'symbol', 'score', ratio)


def test_canonical_hash_and_missing():
    a = table(scores=[None, float('nan'), 3, 4]).replace_schema_metadata({b'x': b'y'})
    b = table(scores=[float('nan'), None, 3, 4]).take(pa.array([3, 2, 1, 0]))
    first, digest, days, symbols, warnings = prepare(a)
    assert digest == prepare(b.combine_chunks())[1]
    assert first.schema == pa.schema([('date', pa.date32()), ('symbol', pa.string()), ('value', pa.float64())])
    assert (days, symbols) == (1, 4)
    assert len(warnings) == 2
    assert math.isnan(first['value'][0].as_py())
    with pytest.raises(ValueError, match='missing score'):
        prepare(a, 0.49)
    with pytest.raises(ValueError, match='missing score'):
        prepare(table(scores=[None] * 4).set_column(2, 'score', pa.array([None] * 4, type=pa.float64())), 1)


def test_types_and_date_validation():
    for dates in ([date(2024, 1, 2)] * 4, pa.array([date(2024, 1, 2)] * 4, type=pa.date64()),
                  pa.array([datetime(2024, 1, 2)] * 4, type=pa.timestamp('ns'))):
        assert prepare(table(dates=dates))[0]['date'].type == pa.date32()
    for dates in ([None, '2024-01-02', '2024-01-02', '2024-01-02'],
                  ['2024-1-02'] * 4, ['2024-02-30'] * 4, [1] * 4,
                  pa.array([1] * 4, type=pa.timestamp('ns')),
                  pa.array([datetime(2024, 1, 2)] * 4, type=pa.timestamp('us', tz='UTC'))):
        with pytest.raises(ValueError):
            prepare(table(dates=dates))
    with pytest.raises(TypeError):
        prepare({})
    with pytest.raises(ValueError, match='column'):
        prepare(table().drop(['score']))
    with pytest.raises(ValueError, match='empty'):
        prepare(table().slice(0, 0))


def test_symbol_score_duplicate_and_warnings():
    for symbols in ([1, 2, 3, 4], [None, 'US:B', 'US:C', 'US:D'],
                    ['', 'US:B', 'US:C', 'US:D'], [' US:A', 'US:B', 'US:C', 'US:D'],
                    ['US:A', 'US:A', 'US:C', 'US:D']):
        with pytest.raises(ValueError):
            prepare(table(symbols=symbols))
    for scores in (['1'] * 4, [1., 2., float('inf'), 4.], [1., 2., float('-inf'), 4.]):
        with pytest.raises(ValueError):
            prepare(table(scores=scores))
    assert any('US:SPY' in w for w in prepare(table(symbols=['A', 'US:B', 'US:C', 'US:D']))[4])
    dates = [(date(2024, 1, 1) + timedelta(days=i)).isoformat() for i in range(20) for _ in range(4)]
    assert prepare(table(dates=dates, symbols=['US:A', 'US:B', 'US:C', 'US:D'] * 20, scores=[1] * 80))[4] == []
    for ratio in (-1, 1.1, float('nan')):
        with pytest.raises(ValueError, match='max_missing_ratio'):
            prepare(table(), ratio)


def test_pandas():
    pytest.importorskip('pandas')
    base = table()
    assert prepare(base)[1] == prepare(base.to_pandas().set_axis([10, 11, 12, 13]))[1]


def test_polars():
    pl = pytest.importorskip('polars')
    base = table()
    assert prepare(base)[1] == prepare(pl.from_arrow(base))[1]


class TestMLHTTP(QuantBenchTests):
    def test_save_predictions_and_backtest(self):
        self.respond('POST', '/api/v1/factors', {'id': 'registered'})
        self.respond('POST', '/api/v1/runs', {'id': 'run'})
        client = QuantBench(self.url)
        client.workspace = self.root
        request = {'factor': '$factor_id', 'nested': [{'v': '$factor_id'}, '$factor_id suffix']}
        result = client.save_predictions(table(), name='Predictions', tags=['test'], backtest=request)
        fid = result['factor_id']
        assert fid == 'ml_' + result['content_sha256'][:12]
        assert result['factor'] == {'id': 'registered'} and result['run'] == {'id': 'run'}
        assert self.server.requests[0][-1] == {'id': fid, 'name': 'Predictions', 'description': '', 'category': 'ml', 'tags': ['test'], 'created_by': 'python', 'source': {'type': 'artifact', 'path': f'artifacts/{fid}.parquet', 'date_col': 'date', 'symbol_col': 'symbol', 'value_col': 'value'}}
        assert self.server.requests[1][-1] == {'factor': fid, 'nested': [{'v': fid}, '$factor_id suffix']}
        assert request['factor'] == '$factor_id'
        assert pq.read_table(self.root / 'artifacts' / f'{fid}.parquet').schema == pa.schema([('date', pa.date32()), ('symbol', pa.string()), ('value', pa.float64())])
        assert client.save_predictions(table().take(pa.array([3, 2, 1, 0])))['factor_id'] == fid
        assert client.save_predictions(table(), factor_id='explicit')['factor_id'] == 'explicit'
        for prefix in ('A', '1a', 'a-b', 'a' * 33):
            with pytest.raises(ValueError, match='id_prefix'):
                client.save_predictions(table(), id_prefix=prefix)
        with pytest.raises(ValueError, match='backtest'):
            client.save_predictions(table(), backtest=[])

    def test_backtest_failure_preserves_factor(self):
        self.respond('POST', '/api/v1/factors', {'id': 'ok'})
        self.respond('POST', '/api/v1/runs', {'error': 'failed'}, 400)
        client = QuantBench(self.url)
        client.workspace = self.root
        with pytest.raises(QuantBenchError) as error:
            client.save_predictions(table(), backtest={'factor': '$factor_id'})
        assert (self.root / 'artifacts' / f'{error.value.factor_id}.parquet').exists()
        assert self.server.requests[0][-1]['id'] == error.value.factor_id

    def test_run_backtest_forwards_request_and_timeout(self):
        self.respond('POST', '/api/v1/runs', {'id': 'run'})
        client = QuantBench(self.url)
        assert client.run_backtest({'nested': {'factor': 'x'}}, timeout=10) == {'id': 'run'}
        assert self.server.requests[-1][-1] == {'nested': {'factor': 'x'}}


def test_duplicate_keys_rejected():
    with pytest.raises(ValueError, match='duplicate'):
        prepare(table(symbols=['US:A', 'US:A', 'US:C', 'US:D']))
