import { helper, more } from '@acme/lib';
import { helper as h2 } from '@acme/lib/src/util/helper';
import { Thing } from '@/sub/thing';
import { Thing as T2 } from 'sub/thing';
import { Thing as T3 } from './sub/thing.js';
import express from 'express';
helper(more); h2(1); new Thing(); new T2(); new T3();
