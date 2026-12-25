// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the cells of a host whose bucket may lack commits they answered for ([`Unuploaded`]):
//! what a daemon draining asks before it says every commit is uploaded, as a host whose disk goes
//! with it is ended once it says so.
//!
//! A cell is one from the moment its uploader opens it, and is struck off as an uploader of its
//! stops having shown the bucket lacks nothing of it, or as its directory goes, deleted, dropped or
//! handed over, its commits with it. So whatever else ends an uploader, a failure, a panic, its
//! runtime's stop, a stop cut short for an opening that never came, leaves the cell here, with
//! nothing to remember to do; and an uploader that failed, its cell opened again since and
//! uploaded, leaves nothing.

use crate::by_dir::ByDir;
use bucket_cell::layout::CellId;

/// The cells of a host whose bucket may lack commits they answered for, by their directories.
pub(crate) type Unuploaded = ByDir<CellId>;
