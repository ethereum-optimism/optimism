package fakebeacon

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/ethereum-optimism/optimism/op-e2e/e2eutils/blobstore"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum/go-ethereum"
	"github.com/ethereum/go-ethereum/beacon/engine"
	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto/kzg4844"
)

// FakeBeacon presents a beacon-node in testing, without leading any chain-building.
// This merely serves a fake beacon API, and holds on to blocks,
// to complement the actual block-building to happen in testing (e.g. through the fake consensus geth module).
type FakeBeacon struct {
	log log.Logger

	// in-memory blob store
	blobStore *blobstore.Store
	blobsLock sync.Mutex

	beaconSrv         *http.Server
	beaconAPIListener net.Listener

	genesisTime uint64
	blockTime   uint64
}

func NewBeacon(log log.Logger, blobStore *blobstore.Store, genesisTime uint64, blockTime uint64) *FakeBeacon {
	return &FakeBeacon{
		log:         log,
		blobStore:   blobStore,
		genesisTime: genesisTime,
		blockTime:   blockTime,
	}
}

func (f *FakeBeacon) Start(addr string) error {
	listener, err := net.Listen("tcp", addr)
	if err != nil {
		return fmt.Errorf("failed to open tcp listener for http beacon api server: %w", err)
	}
	f.beaconAPIListener = listener

	mux := new(http.ServeMux)
	mux.HandleFunc("/eth/v1/beacon/genesis", func(w http.ResponseWriter, r *http.Request) {
		err := json.NewEncoder(w).Encode(&eth.APIGenesisResponse{Data: eth.ReducedGenesisData{GenesisTime: eth.Uint64String(f.genesisTime)}})
		if err != nil {
			f.log.Error("genesis handler err", "err", err)
		}
	})
	mux.HandleFunc("/eth/v1/config/spec", func(w http.ResponseWriter, r *http.Request) {
		err := json.NewEncoder(w).Encode(&eth.APIConfigResponse{Data: eth.ReducedConfigData{
			SecondsPerSlot: eth.Uint64String(f.blockTime),
			SlotDurationMs: eth.Uint64String(f.blockTime * 1000),
		}})
		if err != nil {
			f.log.Error("config handler err", "err", err)
		}
	})
	mux.HandleFunc("/eth/v1/beacon/blobs/", func(w http.ResponseWriter, r *http.Request) {
		blockID := strings.TrimPrefix(r.URL.Path, "/eth/v1/beacon/blobs/")
		slot, err := strconv.ParseUint(blockID, 10, 64)
		if err != nil {
			f.log.Error("could not parse block id from request", "url", r.URL.Path, "err", err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}

		// Clients send the hashes either as repeated params (op-node) or comma-joined in one (kona-node).
		var versionedHashesFromQuery []common.Hash
		for _, param := range r.URL.Query()["versioned_hashes"] {
			for _, h := range strings.Split(param, ",") {
				var hash common.Hash
				if err := hash.UnmarshalText([]byte(h)); err != nil {
					f.log.Error("invalid versioned hash in request", "url", r.URL, "err", err)
					w.WriteHeader(http.StatusBadRequest)
					return
				}
				versionedHashesFromQuery = append(versionedHashesFromQuery, hash)
			}
		}

		blobs, err := f.LoadBlobsByHash(slot, versionedHashesFromQuery)
		if err != nil {
			f.log.Error("failed to load blobs", "slot", slot, "err", err)
			if errors.Is(err, ethereum.NotFound) {
				w.WriteHeader(http.StatusNotFound)
			} else {
				w.WriteHeader(http.StatusInternalServerError)
			}
			return
		}

		if err := json.NewEncoder(w).Encode(&eth.APIBeaconBlobsResponse{Data: blobs}); err != nil {
			f.log.Error("blobs handler err", "err", err)
		}
	})
	f.beaconSrv = &http.Server{
		Handler:           mux,
		ReadTimeout:       time.Second * 20,
		ReadHeaderTimeout: time.Second * 20,
		WriteTimeout:      time.Second * 20,
		IdleTimeout:       time.Second * 20,
	}
	go func() {
		if err := f.beaconSrv.Serve(f.beaconAPIListener); err != nil && !errors.Is(err, http.ErrServerClosed) {
			f.log.Error("failed to start fake-pos beacon server for blobs testing", "err", err)
		}
	}()
	return nil
}

func (f *FakeBeacon) StoreBlobsBundle(slot uint64, bundle *engine.BlobsBundle) error {
	f.blobsLock.Lock()
	defer f.blobsLock.Unlock()

	// Solve for the slot timestamp.
	// slot = (timestamp - genesis) / slot_time
	// timestamp = slot * slot_time + genesis
	slotTimestamp := slot*f.blockTime + f.genesisTime

	for i, b := range bundle.Blobs {
		f.blobStore.StoreBlob(
			slotTimestamp,
			eth.IndexedBlobHash{
				Index: uint64(i),
				Hash:  eth.KZGToVersionedHash(kzg4844.Commitment(bundle.Commitments[i])),
			},
			(*eth.Blob)(b[:]),
		)
	}
	return nil
}

// LoadBlobsByHashreturns a slice of blobs in the given slot, corresponding to the supplied versioned hashes.
// If the provided hashes is empty, all blobs in the store at the supplied timestamp are returned.
// Blobs are ordered by their index in the block.
func (f *FakeBeacon) LoadBlobsByHash(slot uint64, hashes []common.Hash) ([]*eth.Blob, error) {
	f.blobsLock.Lock()
	defer f.blobsLock.Unlock()

	// Solve for the slot timestamp.
	// slot = (timestamp - genesis) / slot_time
	// timestamp = slot * slot_time + genesis
	slotTimestamp := slot*f.blockTime + f.genesisTime

	return f.blobStore.GetBlobsByHash(context.Background(), slotTimestamp, hashes)
}

func (f *FakeBeacon) Close() error {
	var out error
	if f.beaconSrv != nil {
		out = errors.Join(out, f.beaconSrv.Close())
	}
	if f.beaconAPIListener != nil {
		out = errors.Join(out, f.beaconAPIListener.Close())
	}
	return out
}

func (f *FakeBeacon) BeaconAddr() string {
	return "http://" + f.beaconAPIListener.Addr().String()
}
