package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"reflect"
	"strings"
	"sync"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgtype"
	"github.com/jackc/pgx/v5/pgxpool"
)

func check(cond bool, msg string, args ...any) {
	if !cond {
		fmt.Fprintf(os.Stderr, "FAIL: "+msg+"\n", args...)
		os.Exit(1)
	}
}

func mustNoErr(err error, label string) {
	if err != nil {
		fmt.Fprintf(os.Stderr, "FAIL (%s): %v\n", label, err)
		os.Exit(1)
	}
}

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: pgx-compat <dsn>")
		os.Exit(2)
	}
	dsn := os.Args[1]
	ctx, cancel := context.WithTimeout(context.Background(), 45*time.Second)
	defer cancel()

	passed := 0

	// 1. Extended protocol binary codecs: INTERVAL, TIME, TIMESTAMPTZ, JSONB, ENUM, ENUM[], arrays, NUMERIC, UUID.
	conn, err := pgx.Connect(ctx, dsn)
	mustNoErr(err, "connect")
	defer conn.Close(ctx)

	_, err = conn.Exec(ctx, `
		CREATE TYPE order_status AS ENUM ('pending', 'paid', 'shipped', 'cancelled');
		CREATE TABLE pgx_items (
			id BIGINT PRIMARY KEY,
			dur INTERVAL,
			t_of_day TIME,
			created_at TIMESTAMPTZ,
			meta JSONB,
			status order_status,
			history order_status[],
			nums INT4[],
			bigs INT8[],
			tags TEXT[],
			amount NUMERIC(12, 2),
			ext_id UUID
		);
	`)
	mustNoErr(err, "setup schema")

	// 2. pg_type introspection via LoadType for ENUM and _ENUM array + pg_enum query.
	enumTyp, err := conn.LoadType(ctx, "order_status")
	mustNoErr(err, "LoadType(order_status)")
	conn.TypeMap().RegisterType(enumTyp)

	enumArrTyp, err := conn.LoadType(ctx, "_order_status")
	mustNoErr(err, "LoadType(_order_status)")
	conn.TypeMap().RegisterType(enumArrTyp)

	var enumLabels []string
	rows, err := conn.Query(ctx, `
		SELECT e.enumlabel
		FROM pg_enum e
		JOIN pg_type t ON t.oid = e.enumtypid
		WHERE t.typname = 'order_status'
		ORDER BY e.enumsortorder
	`)
	mustNoErr(err, "pg_enum query")
	for rows.Next() {
		var lbl string
		mustNoErr(rows.Scan(&lbl), "scan enumlabel")
		enumLabels = append(enumLabels, lbl)
	}
	mustNoErr(rows.Err(), "rows err")
	rows.Close()
	check(reflect.DeepEqual(enumLabels, []string{"pending", "paid", "shipped", "cancelled"}),
		"unexpected pg_enum labels: %v", enumLabels)
	passed++

	// Binary round-trip (positive/negative/zero/NULL intervals, midnight & microsecond TIME, nested JSONB, arrays, UUID).
	ivPos := pgtype.Interval{Months: 14, Days: 3, Microseconds: 4500000, Valid: true}
	ivNeg := pgtype.Interval{Months: -1, Days: -2, Microseconds: -500000, Valid: true}
	ivZero := pgtype.Interval{Months: 0, Days: 0, Microseconds: 0, Valid: true}
	tmMid := pgtype.Time{Microseconds: 0, Valid: true}
	tmLate := pgtype.Time{Microseconds: (23*3600+59*60+59)*1_000_000 + 999_999, Valid: true}
	tsRef := time.Date(2026, 3, 8, 7, 30, 0, 123456000, time.UTC)
	metaIn := map[string]any{"tier": "pro", "flags": []any{"fast", "v2"}, "nested": map[string]any{"k": float64(7)}}
	uuidIn := pgtype.UUID{Bytes: [16]byte{0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0x4d, 0xef, 0x80, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77}, Valid: true}
	var numIn pgtype.Numeric
	mustNoErr(numIn.Scan("12345.67"), "scan numeric")

	_, err = conn.Exec(ctx,
		`INSERT INTO pgx_items VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)`,
		int64(1), ivPos, tmLate, tsRef, metaIn, "paid",
		[]string{"pending", "paid"}, []int32{10, 20, -3}, []int64{10000000000, -5}, []string{"a", "b"},
		numIn, uuidIn,
	)
	mustNoErr(err, "insert binary row 1")

	_, err = conn.Exec(ctx,
		`INSERT INTO pgx_items VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)`,
		int64(2), ivNeg, tmMid, tsRef.Add(2*time.Hour), map[string]any{"tier": "free"}, "pending",
		[]string{}, []int32{}, []int64{}, []string{},
		nil, nil,
	)
	mustNoErr(err, "insert binary row 2 (empty arrays & NULLs)")

	_, err = conn.Exec(ctx,
		`INSERT INTO pgx_items VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)`,
		int64(3), ivZero, pgtype.Time{Valid: false}, nil, nil, nil, nil, nil, nil, nil, nil, nil,
	)
	mustNoErr(err, "insert binary row 3 (zero interval & NULLs)")

	var (
		gotIv      pgtype.Interval
		gotTm      pgtype.Time
		gotTs      time.Time
		gotMeta    map[string]any
		gotStatus  string
		gotHistory []string
		gotNums    []int32
		gotBigs    []int64
		gotTags    []string
		gotNum     pgtype.Numeric
		gotUUID    pgtype.UUID
	)
	err = conn.QueryRow(ctx,
		`SELECT dur, t_of_day, created_at, meta, status, history, nums, bigs, tags, amount, ext_id FROM pgx_items WHERE id = $1`,
		int64(1),
	).Scan(&gotIv, &gotTm, &gotTs, &gotMeta, &gotStatus, &gotHistory, &gotNums, &gotBigs, &gotTags, &gotNum, &gotUUID)
	mustNoErr(err, "select binary row 1")
	check(gotIv == ivPos, "interval mismatch: %+v vs %+v", gotIv, ivPos)
	check(gotTm == tmLate, "time mismatch: %+v vs %+v", gotTm, tmLate)
	check(gotTs.UTC().Equal(tsRef), "timestamptz mismatch: %v vs %v", gotTs, tsRef)
	check(gotMeta["tier"] == "pro", "jsonb mismatch: %+v", gotMeta)
	check(gotStatus == "paid", "enum mismatch: %q", gotStatus)
	check(reflect.DeepEqual(gotHistory, []string{"pending", "paid"}), "enum[] mismatch: %v", gotHistory)
	check(reflect.DeepEqual(gotNums, []int32{10, 20, -3}), "int4[] mismatch: %v", gotNums)
	check(reflect.DeepEqual(gotBigs, []int64{10000000000, -5}), "int8[] mismatch: %v", gotBigs)
	check(reflect.DeepEqual(gotTags, []string{"a", "b"}), "text[] mismatch: %v", gotTags)
	check(gotUUID == uuidIn, "uuid mismatch: %+v vs %+v", gotUUID, uuidIn)
	gotNumVal, err := gotNum.Float64Value()
	mustNoErr(err, "numeric float64")
	check(gotNumVal.Valid && gotNumVal.Float64 == 12345.67, "numeric mismatch: %+v", gotNumVal)

	// Verify Row 2 binary decode round-trip (negative interval, midnight TIME, empty arrays, NULL numeric/UUID).
	var (
		gotIv2      pgtype.Interval
		gotTm2      pgtype.Time
		gotTs2      time.Time
		gotMeta2    map[string]any
		gotStatus2  string
		gotHistory2 []string
		gotNums2    []int32
		gotBigs2    []int64
		gotTags2    []string
		gotNum2     pgtype.Numeric
		gotUUID2    pgtype.UUID
	)
	err = conn.QueryRow(ctx,
		`SELECT dur, t_of_day, created_at, meta, status, history, nums, bigs, tags, amount, ext_id FROM pgx_items WHERE id = $1`,
		int64(2),
	).Scan(&gotIv2, &gotTm2, &gotTs2, &gotMeta2, &gotStatus2, &gotHistory2, &gotNums2, &gotBigs2, &gotTags2, &gotNum2, &gotUUID2)
	mustNoErr(err, "select binary row 2")
	check(gotIv2 == ivNeg, "row 2 interval mismatch: %+v vs %+v", gotIv2, ivNeg)
	check(gotTm2 == tmMid, "row 2 time mismatch: %+v vs %+v", gotTm2, tmMid)
	check(gotTs2.UTC().Equal(tsRef.Add(2*time.Hour)), "row 2 timestamptz mismatch: %v", gotTs2)
	check(gotMeta2["tier"] == "free", "row 2 jsonb mismatch: %+v", gotMeta2)
	check(gotStatus2 == "pending", "row 2 enum mismatch: %q", gotStatus2)
	check(len(gotHistory2) == 0 && len(gotNums2) == 0 && len(gotBigs2) == 0 && len(gotTags2) == 0,
		"row 2 empty arrays mismatch: hist=%v nums=%v bigs=%v tags=%v", gotHistory2, gotNums2, gotBigs2, gotTags2)
	check(!gotNum2.Valid && !gotUUID2.Valid, "row 2 expected NULL numeric & uuid: num=%+v uuid=%+v", gotNum2, gotUUID2)

	// Verify Row 3 binary decode round-trip (zero interval & NULL columns).
	var (
		gotIv3      pgtype.Interval
		gotTm3      pgtype.Time
		gotTs3      pgtype.Timestamptz
		gotMeta3    map[string]any
		gotStatus3  pgtype.Text
		gotHistory3 []string
		gotNums3    []int32
		gotBigs3    []int64
		gotTags3    []string
		gotNum3     pgtype.Numeric
		gotUUID3    pgtype.UUID
	)
	err = conn.QueryRow(ctx,
		`SELECT dur, t_of_day, created_at, meta, status, history, nums, bigs, tags, amount, ext_id FROM pgx_items WHERE id = $1`,
		int64(3),
	).Scan(&gotIv3, &gotTm3, &gotTs3, &gotMeta3, &gotStatus3, &gotHistory3, &gotNums3, &gotBigs3, &gotTags3, &gotNum3, &gotUUID3)
	mustNoErr(err, "select binary row 3")
	check(gotIv3 == ivZero, "row 3 interval mismatch: %+v vs %+v", gotIv3, ivZero)
	check(!gotTm3.Valid && !gotTs3.Valid && gotMeta3 == nil && !gotStatus3.Valid,
		"row 3 expected NULL time/ts/meta/status: tm=%+v ts=%+v meta=%+v status=%+v", gotTm3, gotTs3, gotMeta3, gotStatus3)
	check(gotHistory3 == nil && gotNums3 == nil && gotBigs3 == nil && gotTags3 == nil,
		"row 3 expected NULL arrays: hist=%v nums=%v bigs=%v tags=%v", gotHistory3, gotNums3, gotBigs3, gotTags3)
	check(!gotNum3.Valid && !gotUUID3.Valid, "row 3 expected NULL numeric & uuid: num=%+v uuid=%+v", gotNum3, gotUUID3)

	// JSONB operators (@>, #>>, ?, jsonb_set).
	var jsonbContains bool
	var nestedVal string
	var updatedTier string
	err = conn.QueryRow(ctx, `
		SELECT
			meta @> '{"tier":"pro"}'::jsonb,
			meta #>> '{nested,k}',
			jsonb_set(meta, '{tier}', '"enterprise"'::jsonb)->>'tier'
		FROM pgx_items WHERE id = 1 AND meta ? 'flags'
	`).Scan(&jsonbContains, &nestedVal, &updatedTier)
	mustNoErr(err, "jsonb operators")
	check(jsonbContains && nestedVal == "7" && updatedTier == "enterprise",
		"jsonb op mismatch: %v %q %q", jsonbContains, nestedVal, updatedTier)
	passed++

	// 3. Non-UTC TimeZone (America/New_York & Europe/Prague) + DST spring-forward instant equality + AT TIME ZONE.
	_, err = conn.Exec(ctx, "SET TIME ZONE 'America/New_York'")
	mustNoErr(err, "SET TIME ZONE America/New_York")
	var tzName string
	mustNoErr(conn.QueryRow(ctx, "SHOW timezone").Scan(&tzName), "SHOW timezone")
	check(tzName == "America/New_York", "expected America/New_York, got %q", tzName)

	var tsNY time.Time
	var wallNY string
	err = conn.QueryRow(ctx,
		"SELECT created_at, to_char(created_at AT TIME ZONE 'America/New_York', 'YYYY-MM-DD HH24:MI:SS') FROM pgx_items WHERE id = 1",
	).Scan(&tsNY, &wallNY)
	mustNoErr(err, "select non-UTC timestamptz")
	check(tsNY.UTC().Equal(tsRef), "NY UTC instant mismatch: %v vs %v", tsNY, tsRef)
	// 2026-03-08 07:30:00Z is 03:30:00 EDT (post spring-forward in America/New_York).
	check(wallNY == "2026-03-08 03:30:00", "NY DST wall clock mismatch: %q", wallNY)

	_, err = conn.Exec(ctx, "SET TIME ZONE 'Europe/Prague'")
	mustNoErr(err, "SET TIME ZONE Europe/Prague")
	var tsPrague time.Time
	mustNoErr(conn.QueryRow(ctx, "SELECT created_at FROM pgx_items WHERE id = 1").Scan(&tsPrague), "select Prague timestamptz")
	check(tsPrague.UTC().Equal(tsRef), "Prague UTC instant mismatch: %v vs %v", tsPrague, tsRef)
	_, err = conn.Exec(ctx, "RESET TIME ZONE")
	mustNoErr(err, "RESET TIME ZONE")
	passed++

	// 4. Simple protocol text codecs (QueryExecModeSimpleProtocol) for INTERVAL, TIME, TIMESTAMPTZ, JSONB, ENUM, arrays.
	var (
		sIv     pgtype.Interval
		sTm     pgtype.Time
		sTs     time.Time
		sMeta   map[string]any
		sStatus string
		sNums   []int32
		sTags   []string
	)
	err = conn.QueryRow(ctx,
		`SELECT dur, t_of_day, created_at, meta, status, nums, tags FROM pgx_items WHERE id = 1`,
		pgx.QueryExecModeSimpleProtocol,
	).Scan(&sIv, &sTm, &sTs, &sMeta, &sStatus, &sNums, &sTags)
	mustNoErr(err, "simple protocol text codecs")
	check(sIv == ivPos && sTm == tmLate && sTs.UTC().Equal(tsRef) && sStatus == "paid",
		"simple protocol mismatch: iv=%+v tm=%+v ts=%v st=%q", sIv, sTm, sTs, sStatus)
	check(reflect.DeepEqual(sNums, []int32{10, 20, -3}) && reflect.DeepEqual(sTags, []string{"a", "b"}),
		"simple protocol array mismatch: %v %v", sNums, sTags)
	passed++

	// 5. Prepared statement cache (Prepare / repeated execute / Deallocate) + concurrent pgxpool.
	_, err = conn.Prepare(ctx, "get_item_by_id", "SELECT id, status::text FROM pgx_items WHERE id = $1")
	mustNoErr(err, "Prepare")
	for _, tc := range []struct {
		id     int64
		status string
	}{{1, "paid"}, {2, "pending"}} {
		var rid int64
		var rst string
		mustNoErr(conn.QueryRow(ctx, "get_item_by_id", tc.id).Scan(&rid, &rst), "exec prepared")
		check(rid == tc.id && rst == tc.status, "prepared mismatch: %d %q", rid, rst)
	}
	mustNoErr(conn.Deallocate(ctx, "get_item_by_id"), "Deallocate")

	pool, err := pgxpool.New(ctx, dsn)
	mustNoErr(err, "pgxpool.New")
	defer pool.Close()

	var wg sync.WaitGroup
	errCh := make(chan error, 8)
	for i := 0; i < 8; i++ {
		wg.Add(1)
		go func(n int) {
			defer wg.Done()
			target := int64((n % 2) + 1)
			var got int64
			if qErr := pool.QueryRow(ctx, "SELECT id FROM pgx_items WHERE id = $1", target).Scan(&got); qErr != nil {
				errCh <- qErr
				return
			}
			if got != target {
				errCh <- fmt.Errorf("pool mismatch: got %d want %d", got, target)
			}
		}(i)
	}
	wg.Wait()
	close(errCh)
	for pErr := range errCh {
		mustNoErr(pErr, "pgxpool concurrent query")
	}
	passed++

	// 6. BEGIN READ ONLY (pgx.TxOptions{AccessMode: pgx.ReadOnly}): reads succeed, writes & nextval fail with 25006.
	_, err = conn.Exec(ctx, "CREATE SEQUENCE pgx_ro_seq START 1")
	mustNoErr(err, "create sequence")

	roTx, err := conn.BeginTx(ctx, pgx.TxOptions{AccessMode: pgx.ReadOnly})
	mustNoErr(err, "BeginTx ReadOnly")
	var cnt int64
	mustNoErr(roTx.QueryRow(ctx, "SELECT COUNT(*) FROM pgx_items").Scan(&cnt), "read inside RO tx")
	check(cnt == 3, "expected 3 rows, got %d", cnt)

	_, err = roTx.Exec(ctx, "DELETE FROM pgx_items WHERE id = 1")
	var pgErr *pgconn.PgError
	check(errors.As(err, &pgErr) && pgErr.Code == "25006", "expected 25006 on RO DELETE, got %v", err)
	mustNoErr(roTx.Rollback(ctx), "rollback RO tx 1")

	roTx2, err := conn.BeginTx(ctx, pgx.TxOptions{AccessMode: pgx.ReadOnly})
	mustNoErr(err, "BeginTx ReadOnly 2")
	var seqVal int64
	err = roTx2.QueryRow(ctx, "SELECT nextval('pgx_ro_seq')").Scan(&seqVal)
	check(errors.As(err, &pgErr) && pgErr.Code == "25006", "expected 25006 on RO nextval, got %v", err)
	mustNoErr(roTx2.Rollback(ctx), "rollback RO tx 2")
	passed++

	// 7. CopyFrom (Option A): PgConn().CopyFrom for text & csv + assert clean 0A000 & connection liveness on binary CopyFrom.
	_, err = conn.Exec(ctx, "CREATE TABLE pgx_copy_t (id BIGINT PRIMARY KEY, label TEXT, note TEXT)")
	mustNoErr(err, "create pgx_copy_t")

	textPayload := "1\talpha\t\\N\n2\tbeta\twith\\ttab\n"
	tag, err := conn.PgConn().CopyFrom(ctx, strings.NewReader(textPayload), "COPY pgx_copy_t (id, label, note) FROM STDIN WITH (FORMAT text)")
	mustNoErr(err, "PgConn CopyFrom text")
	check(tag.RowsAffected() == 2, "expected 2 rows from text COPY, got %d", tag.RowsAffected())

	csvPayload := "3,\"gamma, quoted\",\"say \"\"hi\"\"\"\n4,delta,\n"
	tag, err = conn.PgConn().CopyFrom(ctx, strings.NewReader(csvPayload), "COPY pgx_copy_t (id, label, note) FROM STDIN WITH (FORMAT csv)")
	mustNoErr(err, "PgConn CopyFrom csv")
	check(tag.RowsAffected() == 2, "expected 2 rows from csv COPY, got %d", tag.RowsAffected())

	// Binary conn.CopyFrom is an intentional non-goal -> must fail cleanly with 0A000 and keep connection alive.
	_, binErr := conn.CopyFrom(
		ctx,
		pgx.Identifier{"pgx_copy_t"},
		[]string{"id", "label", "note"},
		pgx.CopyFromRows([][]any{{int64(99), "bin", "nope"}}),
	)
	check(errors.As(binErr, &pgErr) && pgErr.Code == "0A000", "expected 0A000 on binary CopyFrom, got %v", binErr)

	// Verify connection liveness and exact values loaded by text & csv COPY.
	cRows, err := conn.Query(ctx, "SELECT id, label, note FROM pgx_copy_t ORDER BY id")
	mustNoErr(err, "query pgx_copy_t after binary 0A000")
	type copyRow struct {
		id    int64
		label string
		note  *string
	}
	var loaded []copyRow
	for cRows.Next() {
		var r copyRow
		mustNoErr(cRows.Scan(&r.id, &r.label, &r.note), "scan copyRow")
		loaded = append(loaded, r)
	}
	mustNoErr(cRows.Err(), "cRows err")
	cRows.Close()
	check(len(loaded) == 4, "expected 4 rows in pgx_copy_t, got %d", len(loaded))
	check(loaded[0].id == 1 && loaded[0].label == "alpha" && loaded[0].note == nil, "row 1 mismatch: %+v", loaded[0])
	check(loaded[1].id == 2 && loaded[1].label == "beta" && loaded[1].note != nil && *loaded[1].note == "with\ttab", "row 2 mismatch: %+v", loaded[1])
	check(loaded[2].id == 3 && loaded[2].label == "gamma, quoted" && loaded[2].note != nil && *loaded[2].note == `say "hi"`, "row 3 mismatch: %+v", loaded[2])
	check(loaded[3].id == 4 && loaded[3].label == "delta" && loaded[3].note == nil, "row 4 mismatch: %+v", loaded[3])
	passed++

	fmt.Printf("PGX_PASSED=%d\n", passed)
}
